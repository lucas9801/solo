use std::{cmp, path::PathBuf, process::ExitStatus, sync::Arc, time::Duration};

use crate::{
    TerminalView,
    agent_install::{AgentInventory, install_menu_entries},
    default_working_directory,
    persistence::{
        SerializedItems, SerializedTerminalPanel, deserialize_terminal_panel, serialize_pane_group,
    },
};
use breadcrumbs::Breadcrumbs;
use collections::HashMap;
use db::kvp::KeyValueStore;
use futures::{channel::oneshot, future::join_all};
use gpui::{
    Action, Anchor, App, AsyncApp, AsyncWindowContext, Context, Entity, EventEmitter, FocusHandle,
    Focusable, IntoElement, ParentElement, Pixels, Render, Styled, Task, TaskExt, WeakEntity,
    Window, actions,
};
use itertools::Itertools;
use project::{Fs, Project};

use settings::{Settings, TerminalDockPosition};
use task::{RevealStrategy, RevealTarget, Shell, ShellBuilder, SpawnInTerminal, TaskId};
use terminal::{Terminal, terminal_settings::TerminalSettings};
use ui::{
    ButtonLike, Clickable, CommonAnimationExt, ContextMenu, ContextMenuEntry, FluentBuilder,
    PopoverMenu, SplitButton, Toggleable, Tooltip, prelude::*,
};
use util::{ResultExt, TryFutureExt, defer};
use workspace::{
    ActivateNextPane, ActivatePane, ActivatePaneDown, ActivatePaneLeft, ActivatePaneRight,
    ActivatePaneUp, ActivatePreviousPane, DraggedTab, MoveItemToPane, MoveItemToPaneInDirection,
    MovePaneDown, MovePaneLeft, MovePaneRight, MovePaneUp, Pane, PaneGroup, SplitDirection,
    SplitDown, SplitLeft, SplitMode, SplitRight, SplitUp, SwapPaneDown, SwapPaneLeft, SwapPaneRight,
    SwapPaneUp, ToggleZoom, Workspace,
    dock::{DockPosition, Panel, PanelEvent, PanelHandle},
    move_active_item, pane,
};

use anyhow::{Result, anyhow};
use solo_actions::assistant::InlineAssist;

// SOLO: what the terminal-first layout's terminal column shows with no terminals.
pub(crate) mod empty_state;

// SOLO: shared with the workspace, whose terminal-first layout keeps the
// bottom dock for this panel.
const TERMINAL_PANEL_KEY: &str = workspace::dock::TERMINAL_PANEL_KEY;

actions!(
    terminal_panel,
    [
        /// Toggles the terminal panel.
        Toggle,
        /// Toggles focus on the terminal panel.
        ToggleFocus
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _: &mut Context<Workspace>| {
            workspace.register_action(TerminalPanel::new_terminal);
            workspace.register_action(TerminalPanel::open_terminal);
            workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
                if is_enabled_in_workspace(workspace, cx) {
                    workspace.toggle_panel_focus::<TerminalPanel>(window, cx);
                }
            });
            workspace.register_action(|workspace, _: &Toggle, window, cx| {
                if is_enabled_in_workspace(workspace, cx) {
                    if !workspace.toggle_panel_focus::<TerminalPanel>(window, cx) {
                        workspace.close_panel::<TerminalPanel>(window, cx);
                    }
                }
            });
        },
    )
    .detach();
}

pub struct TerminalPanel {
    pub(crate) active_pane: Entity<Pane>,
    pub(crate) center: PaneGroup,
    focus_handle: FocusHandle,
    fs: Arc<dyn Fs>,
    workspace: WeakEntity<Workspace>,
    pending_serialization: Task<Option<()>>,
    // SOLO: crate-visible for a terminal moved here from another tab.
    pub(crate) pending_terminals_to_add: usize,
    // SOLO: crate-visible so a terminal moved here from another tab can wait
    // for it (workspace_grouping).
    pub(crate) restoring: bool,
    _restoration: Task<()>,
    deferred_tasks: HashMap<TaskId, Task<()>>,
    assistant_enabled: bool,
    active: bool,
    // SOLO
    empty_state: empty_state::EmptyState,
    _agent_inventory: gpui::Subscription,
}

impl TerminalPanel {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project();
        let pane = new_terminal_pane(workspace.weak_handle(), project.clone(), false, window, cx);
        let center = PaneGroup::new(pane.clone());
        let agent_inventory = AgentInventory::global(cx);
        // A remote project's agents aren't on this machine: no look for it.
        if project.read(cx).is_local() {
            agent_inventory.update(cx, |inventory, cx| inventory.look_once(cx));
        }
        let terminal_panel = Self {
            center,
            active_pane: pane,
            focus_handle: cx.focus_handle(),
            fs: workspace.app_state().fs.clone(),
            workspace: workspace.weak_handle(),
            pending_serialization: Task::ready(None),
            pending_terminals_to_add: 0,
            restoring: false,
            _restoration: Task::ready(()),
            deferred_tasks: HashMap::default(),
            assistant_enabled: false,
            active: false,
            empty_state: Default::default(),
            _agent_inventory: cx.observe(&agent_inventory, |_, _, cx| cx.notify()),
        };
        terminal_panel
    }

    /// Whether the panes show the inline assist button. SOLO: only that:
    /// each pane gets the terminal's tab bar buttons when it's made (see
    /// `new_terminal_pane`), and reads this when it draws them.
    pub fn set_assistant_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.assistant_enabled == enabled {
            return;
        }
        self.assistant_enabled = enabled;
        for pane in self.center.panes() {
            pane.update(cx, |_, cx| cx.notify());
        }
    }
}

/// SOLO: the terminal's tab bar buttons ("+" with New Terminal, New Terminal
/// in New Worktree… and Run Workflow…, inline assist, split, zoom), in place
/// of the editor's, for every pane of `terminal_panel`: set where the pane is
/// made, so no pane misses them (restored, split, moved to).
fn set_terminal_tab_bar_buttons(
    pane: &mut Pane,
    terminal_panel: WeakEntity<TerminalPanel>,
    cx: &mut Context<Pane>,
) {
    pane.set_render_tab_bar_buttons(cx, move |pane, window, cx| {
        let assistant_enabled = terminal_panel
            .upgrade()
            .is_some_and(|terminal_panel| terminal_panel.read(cx).assistant_enabled);
        let split_context = pane
            .active_item()
            .and_then(|item| item.downcast::<TerminalView>())
            .map(|terminal_view| terminal_view.read(cx).focus_handle.clone());
        let has_focused_rename_editor = pane
            .active_item()
            .and_then(|item| item.downcast::<TerminalView>())
            .is_some_and(|view| view.read(cx).rename_editor_is_focused(window, cx));
        if !pane.has_focus(window, cx)
            && !pane.context_menu_focused(window, cx)
            && !has_focused_rename_editor
        {
            return (None, None);
        }
        let focus_handle = pane.focus_handle(cx);
        let menu_panel = terminal_panel.clone();
        // SOLO: read here, while the pane draws: never while the workspace
        // is being updated (the pane is drawn after the workspace's render
        // returns). Drawing the button reads the workspace, so the pane is
        // drawn again when a file opens or the column is zoomed.
        let shows_terminal_beside_editor = !pane.is_zoomed()
            && workspace::dock::terminal_first_layout(cx)
            && terminal_panel
                .upgrade()
                .and_then(|terminal_panel| terminal_panel.read(cx).workspace.upgrade())
                .is_some_and(|workspace| workspace.read(cx).shows_terminal_beside_editor(cx));
        let right_children = h_flex()
            .gap(DynamicSpacing::Base02.rems(cx))
            .child(
                PopoverMenu::new("terminal-tab-bar-popover-menu")
                    .trigger_with_tooltip(
                        IconButton::new("plus", IconName::Plus).icon_size(IconSize::Small),
                        Tooltip::text("New…"),
                    )
                    .anchor(Anchor::TopRight)
                    .with_handle(pane.new_item_context_menu_handle.clone())
                    .menu(move |window, cx| {
                        let focus_handle = focus_handle.clone();
                        // SOLO: the installed agents, and a way to install more.
                        let workspace = menu_panel
                            .upgrade()
                            .map(|terminal_panel| terminal_panel.read(cx).workspace.clone());
                        let (agents, can_install) = install_menu_entries(workspace.as_ref(), cx);
                        let menu = ContextMenu::build(window, cx, |menu, _, cx| {
                            // SOLO: a terminal in a new git
                            // worktree, and workflows (with the
                            // project's tasks) in place of Spawn Task.
                            let mut menu = menu.context(focus_handle.clone()).action(
                                "New Terminal",
                                workspace::NewTerminal::default().boxed_clone(),
                            );
                            let background = cx.theme().colors().elevated_surface_background;
                            for agent in agents {
                                let workspace = workspace.clone();
                                let command = agent.spec.command;
                                // Without a logo, a plain terminal icon keeps
                                // the names aligned.
                                let (icon, color) = crate::agent_tab::agent_logo_icon(
                                    agent.spec.name,
                                    background,
                                    cx,
                                )
                                .map_or((IconName::Terminal, Color::Muted), |(icon, color)| {
                                    (icon, Color::Custom(color))
                                });
                                let entry = ContextMenuEntry::new(agent.spec.name)
                                    .icon(icon)
                                    .icon_position(IconPosition::Start)
                                    .icon_color(color);
                                menu = menu.item(entry.handler(move |window, cx| {
                                    if let Some(workspace) = &workspace {
                                        workspace
                                            .update(cx, |workspace, cx| {
                                                crate::agent_context::start_in_new_terminal(
                                                    workspace, command, window, cx,
                                                )
                                            })
                                            .log_err();
                                    }
                                }));
                            }
                            menu = menu
                                .separator()
                                .action(
                                    util::i18n::tr(
                                        "New Terminal in New Worktree…",
                                        "在新工作树中新建终端…",
                                    ),
                                    solo_actions::agent_task::NewAgentTask.boxed_clone(),
                                )
                                .action(
                                    util::i18n::tr("Run Workflow…", "运行工作流…"),
                                    crate::run_workflow::RunWorkflow.boxed_clone(),
                                );
                            if can_install {
                                menu = menu.separator().action(
                                    util::i18n::tr("Install Agents…", "安装 agent…"),
                                    crate::agent_install::InstallAgents.boxed_clone(),
                                );
                            }
                            menu
                        });

                        Some(menu)
                    }),
            )
            .when(assistant_enabled, |this| {
                this.when_some(split_context.clone(), |this, focus_handle| {
                    this.child(InlineAssistTabBarButton { focus_handle })
                })
            })
            .child(
                PopoverMenu::new("terminal-pane-tab-bar-split")
                    .trigger_with_tooltip(
                        IconButton::new("terminal-pane-split", IconName::Split)
                            .icon_size(IconSize::Small),
                        Tooltip::text("Split Pane"),
                    )
                    .anchor(Anchor::TopRight)
                    .with_handle(pane.split_item_context_menu_handle.clone())
                    .menu({
                        move |window, cx| {
                            ContextMenu::build(window, cx, |menu, _, _| {
                                menu.when_some(
                                    split_context.clone(),
                                    |menu, split_context| menu.context(split_context),
                                )
                                .action("Split Right", SplitRight::default().boxed_clone())
                                .action("Split Left", SplitLeft::default().boxed_clone())
                                .action("Split Up", SplitUp::default().boxed_clone())
                                .action("Split Down", SplitDown::default().boxed_clone())
                            })
                            .into()
                        }
                    }),
            )
            .child({
                let zoomed = pane.is_zoomed();
                IconButton::new("toggle_zoom", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .toggle_state(zoomed)
                    .selected_icon(IconName::Minimize)
                    .on_click(cx.listener(|pane, _, window, cx| {
                        pane.toggle_zoom(&workspace::ToggleZoom, window, cx);
                    }))
                    .tooltip(move |_window, cx| {
                        Tooltip::for_action(
                            if zoomed { "Zoom Out" } else { "Zoom In" },
                            &ToggleZoom,
                            cx,
                        )
                    })
            })
            // SOLO: the terminal-first layout swaps its terminal column and
            // the editor from here, while both are shown.
            .when(shows_terminal_beside_editor, |this| {
                let tooltip = util::i18n::tr("Swap Terminal and Editor", "交换终端和编辑器");
                this.child(
                    IconButton::new("swap-terminal-and-editor", IconName::ArrowRightLeft)
                        .icon_size(IconSize::Small)
                        .aria_label(tooltip)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                workspace::SwapTerminalAndEditor.boxed_clone(),
                                cx,
                            )
                        })
                        .tooltip(move |_window, cx| {
                            Tooltip::for_action(tooltip, &workspace::SwapTerminalAndEditor, cx)
                        }),
                )
            })
            // SOLO: the terminal-first layout hides its terminal
            // column from here (and shows it from the activity bar).
            .when(workspace::dock::terminal_first_layout(cx), |this| {
                let tooltip = util::i18n::tr("Hide Terminal", "隐藏终端栏");
                // Pointing the way the column goes.
                let icon = if workspace::dock::terminal_column_on_right(cx) {
                    IconName::HideTerminalColumnRight
                } else {
                    IconName::HideTerminalColumn
                };
                this.child(
                    IconButton::new("hide-terminal-column", icon)
                        .icon_size(IconSize::Small)
                        .aria_label(tooltip)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                workspace::ToggleBottomDock.boxed_clone(),
                                cx,
                            )
                        })
                        .tooltip(move |_window, cx| {
                            Tooltip::for_action(tooltip, &workspace::ToggleBottomDock, cx)
                        }),
                )
            })
            .into_any_element()
            .into();
        (None, right_children)
    });
}

impl TerminalPanel {
    fn serialization_key(workspace: &Workspace) -> Option<String> {
        workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())
            .map(|id| format!("{:?}-{:?}", TERMINAL_PANEL_KEY, id))
    }

    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        let terminal_panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| TerminalPanel::new(workspace, window, cx))
        })?;

        workspace
            .update(&mut cx, |workspace, _| {
                workspace.set_terminal_provider(TerminalProvider(terminal_panel.clone()))
            })
            .ok();

        terminal_panel.update_in(&mut cx, |panel, window, cx| {
            panel.restoring = true;
            panel._restoration = cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |terminal_panel, cx| {
                    let restored = Self::restore_serialized_state(
                        workspace.clone(),
                        terminal_panel.clone(),
                        cx,
                    )
                    .await
                    .log_err()
                    .unwrap_or(false);
                    let default_shell_task = terminal_panel
                        .update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.finish_restoration(restored, window, cx)
                        })
                        .ok()
                        .flatten();
                    if let Some(task) = default_shell_task {
                        task.await.log_err();
                    }
                    Self::delete_closed_terminals(workspace, terminal_panel, cx)
                        .await
                        .log_err();
                }
            });
        })?;

        Ok(terminal_panel)
    }

    pub(crate) fn finish_restoration(
        &mut self,
        restored: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<WeakEntity<Terminal>>>> {
        self.restoring = false;
        let has_terminals = self
            .center
            .panes()
            .into_iter()
            .any(|pane| pane.read(cx).items_len() > 0);
        if restored || has_terminals {
            self.serialize(cx);
        }
        cx.notify();
        if self.active && self.has_no_terminals(cx) {
            let working_directory = self
                .workspace
                .update(cx, |workspace, cx| default_working_directory(workspace, cx))
                .ok()
                .flatten();
            Some(self.add_terminal_shell(
                false,
                working_directory,
                RevealStrategy::Always,
                window,
                cx,
            ))
        } else {
            None
        }
    }

    async fn restore_serialized_state(
        workspace: WeakEntity<Workspace>,
        terminal_panel: WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        let mut restored = false;
        if let Some((database_id, serialization_key, kvp)) = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .database_id()
                    .zip(TerminalPanel::serialization_key(workspace))
                    .map(|(id, key)| (id, key, KeyValueStore::global(cx)))
            })
            .ok()
            .flatten()
            && let Some(serialized_panel) = cx
                .background_spawn(async move { kvp.read_kvp(&serialization_key) })
                .await
                .log_err()
                .flatten()
                .map(|panel| serde_json::from_str::<SerializedTerminalPanel>(&panel))
                .transpose()
                .log_err()
                .flatten()
        {
            let started_at = std::time::Instant::now();
            let deserialized = workspace
                .update_in(cx, |workspace, window, cx| {
                    deserialize_terminal_panel(
                        workspace.weak_handle(),
                        workspace.project().clone(),
                        database_id,
                        serialized_panel,
                        terminal_panel.clone(),
                        window,
                        cx,
                    )
                })?
                .await;
            if let Some(restored_terminals) = deserialized.log_err() {
                restored = restored_terminals > 0;
                log::debug!(
                    "terminal panel: restored {restored_terminals} serialized terminal(s) in {:?}",
                    started_at.elapsed()
                );
            }
        }

        let should_focus = workspace
            .update_in(cx, |workspace, window, cx| {
                !workspace.has_active_modal(window, cx)
                    && terminal_panel.upgrade().is_some_and(|terminal_panel| {
                        workspace.active_item(cx).is_none()
                            && workspace
                                .is_dock_at_position_open(terminal_panel.position(window, cx), cx)
                    })
            })
            .unwrap_or(false);
        if should_focus {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.active_pane.update(cx, |pane, cx| {
                        pane.focus_active_item(window, cx);
                    });
                })
                .ok();
        }
        Ok(restored)
    }

    /// SOLO: deletes the saved terminals of the workspace that aren't open
    /// any more, once its center is restored too. The center's terminals and
    /// the panel's are saved in one table, each side is restored on its own,
    /// and what one hasn't restored yet must stay.
    async fn delete_closed_terminals(
        workspace: WeakEntity<Workspace>,
        terminal_panel: WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        while workspace.read_with(cx, |workspace, _| workspace.is_restoring())? {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
        }
        let Some((workspace_id, open)) = workspace.update(cx, |workspace, cx| {
            workspace
                .database_id()
                .zip(Self::open_terminals(&terminal_panel, workspace, cx))
        })?
        else {
            return Ok(());
        };
        let open = open
            .iter()
            .map(|terminal| terminal.entity_id().as_u64())
            .collect();
        cx.update(|_, cx| TerminalView::delete_all_but(open, workspace_id, cx))?
            .await?;
        // Saved again: one opened meanwhile was deleted, and one restored may
        // have been saved over another that had its item id.
        workspace.update(cx, |workspace, cx| {
            for terminal in Self::open_terminals(&terminal_panel, workspace, cx)
                .into_iter()
                .flatten()
            {
                terminal.update(cx, |terminal, cx| terminal.mark_needs_serialize(cx));
            }
        })
    }

    /// The terminals of the panel and of the workspace's center.
    fn open_terminals(
        terminal_panel: &WeakEntity<Self>,
        workspace: &Workspace,
        cx: &App,
    ) -> Option<Vec<Entity<TerminalView>>> {
        let terminal_panel = terminal_panel.upgrade()?;
        let mut terminals: Vec<_> = terminal_panel
            .read(cx)
            .center
            .panes()
            .into_iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items_of_type::<TerminalView>()
                    .collect::<Vec<_>>()
            })
            .collect();
        terminals.extend(workspace.items_of_type::<TerminalView>(cx));
        Some(terminals)
    }

    fn handle_pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &pane::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            pane::Event::ActivateItem { .. } => self.serialize(cx),
            pane::Event::RemovedItem { item } => {
                // The workspace only emits item events for its center panes, so
                // forward them for the terminal panel's panes too, letting
                // listeners like the tab switcher see terminals being closed.
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |_, cx| {
                        cx.emit(workspace::Event::ItemRemoved {
                            item_id: item.item_id(),
                        })
                    });
                }
                self.serialize(cx);
            }
            pane::Event::Remove { focus_on_pane } => {
                let pane_count_before_removal = self.center.panes().len();
                let _removal_result = self.center.remove(pane, cx);
                if pane_count_before_removal == 1 {
                    self.center.first_pane().update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    });
                    // SOLO: the terminal-first layout keeps its terminal column
                    // and shows the empty state in it.
                    if self.keeps_column_when_empty(window, cx) {
                        if crate::agent_install::is_local(&self.workspace, cx) {
                            AgentInventory::global(cx)
                                .update(cx, |inventory, cx| inventory.look(false, cx));
                        }
                        cx.notify();
                    } else {
                        cx.emit(PanelEvent::Close);
                    }
                } else if let Some(focus_on_pane) =
                    focus_on_pane.as_ref().or_else(|| self.center.panes().pop())
                {
                    focus_on_pane.focus_handle(cx).focus(window, cx);
                }
            }
            pane::Event::ZoomIn => {
                for pane in self.center.panes() {
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(true, cx);
                    })
                }
                cx.emit(PanelEvent::ZoomIn);
                cx.notify();
            }
            pane::Event::ZoomOut => {
                for pane in self.center.panes() {
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    })
                }
                cx.emit(PanelEvent::ZoomOut);
                cx.notify();
            }
            pane::Event::AddItem { item } => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        item.added_to_pane(workspace, pane.clone(), window, cx);
                        cx.emit(workspace::Event::ItemAdded {
                            item: item.boxed_clone(),
                        });
                    });
                    // SOLO: once the dock has opened for the new terminal; not
                    // in a workspace tab in the background, as one a terminal
                    // moved to.
                    let workspace = workspace.downgrade();
                    window.defer(cx, move |window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                let is_shown = workspace
                                    .multi_workspace()
                                    .and_then(|multi_workspace| multi_workspace.upgrade())
                                    .is_none_or(|multi_workspace| {
                                        multi_workspace.read(cx).workspace() == &cx.entity()
                                    });
                                if is_shown {
                                    workspace.focus_terminal_if_unfocused(window, cx)
                                }
                            })
                            .ok();
                    });
                }
                self.serialize(cx);
            }
            &pane::Event::Split { direction, mode } => {
                match mode {
                    // SOLO: splitting a terminal pane (the split button's menu,
                    // pane::SplitRight and the rest) moves its terminal to the
                    // new pane rather than starting another one.
                    SplitMode::ClonePane if pane.read(cx).items_len() > 0 => {
                        self.split_moving_active_terminal(pane, direction, window, cx);
                    }
                    SplitMode::ClonePane | SplitMode::EmptyPane => {
                        let clone = matches!(mode, SplitMode::ClonePane);
                        let new_pane = self.new_pane_with_active_terminal(clone, window, cx);
                        let pane = pane.clone();
                        cx.spawn_in(window, async move |panel, cx| {
                            let Some(new_pane) = new_pane.await else {
                                return;
                            };
                            panel
                                .update_in(cx, |panel, window, cx| {
                                    panel.center.split(&pane, &new_pane, direction, cx);
                                    window.focus(&new_pane.focus_handle(cx), cx);
                                })
                                .ok();
                        })
                        .detach();
                    }
                    SplitMode::MovePane => {
                        let Some(item) =
                            pane.update(cx, |pane, cx| pane.take_active_item(window, cx))
                        else {
                            return;
                        };
                        let Ok(project) = self
                            .workspace
                            .update(cx, |workspace, _| workspace.project().clone())
                        else {
                            return;
                        };
                        let new_pane =
                            new_terminal_pane(self.workspace.clone(), project, false, window, cx);
                        new_pane.update(cx, |pane, cx| {
                            pane.add_item(item, true, true, None, window, cx);
                        });
                        self.center.split(&pane, &new_pane, direction, cx);
                        window.focus(&new_pane.focus_handle(cx), cx);
                    }
                };
            }
            pane::Event::Focus => {
                self.active_pane = pane.clone();
            }
            pane::Event::ItemPinned | pane::Event::ItemUnpinned => {
                self.serialize(cx);
            }

            _ => {}
        }
    }

    /// SOLO: what splitting a terminal pane does. The pane's active terminal
    /// goes to a new pane on the `direction` side, focused, with its pin and
    /// the pane's zoom. A pane with no other terminal keeps it and gets a new
    /// one, in its directory, on the other side.
    fn split_moving_active_terminal(
        &mut self,
        pane: &Entity<Pane>,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (items_len, is_zoomed, was_pinned) = {
            let pane = pane.read(cx);
            (
                pane.items_len(),
                pane.is_zoomed(),
                pane.active_item_index() < pane.pinned_count(),
            )
        };
        if items_len <= 1 {
            let new_pane = self.new_pane_beside_active_terminal(pane, window, cx);
            let pane = pane.clone();
            cx.spawn_in(window, async move |panel, cx| {
                let Some(new_pane) = new_pane.await else {
                    return;
                };
                panel
                    .update_in(cx, |panel, window, cx| {
                        panel
                            .center
                            .split(&pane, &new_pane, direction.opposite(), cx);
                        pane.update(cx, |pane, cx| pane.focus_active_item(window, cx));
                        panel.serialize(cx);
                    })
                    .ok();
            })
            .detach();
            return;
        }
        let Ok(project) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone())
        else {
            return;
        };
        let Some(item) = pane.update(cx, |pane, cx| pane.take_active_item(window, cx)) else {
            return;
        };
        let new_pane = new_terminal_pane(self.workspace.clone(), project, is_zoomed, window, cx);
        new_pane.update(cx, |new_pane, cx| {
            new_pane.add_item(item, true, true, None, window, cx);
            if was_pinned {
                new_pane.set_pinned_count(1);
            }
        });
        self.center.split(pane, &new_pane, direction, cx);
        // SOLO: the panel's pane before the focus gets there (on the next
        // frame): the terminal-first layout focuses the panel's pane when a
        // terminal is added, which would be the pane the terminal left.
        self.active_pane = new_pane.clone();
        window.focus(&new_pane.focus_handle(cx), cx);
        self.serialize(cx);
    }

    /// SOLO: a pane with a new terminal in the directory of `pane`'s active
    /// terminal (the default one when it has none), zoomed as `pane` is. A
    /// new shell rather than a clone of the terminal: a clone would share
    /// its terminal id (`SOLO_TERMINAL_ID`).
    fn new_pane_beside_active_terminal(
        &mut self,
        pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Pane>>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        let workspace = workspace.read(cx);
        let database_id = workspace.database_id();
        let weak_workspace = self.workspace.clone();
        let project = workspace.project().clone();
        let pane = pane.read(cx);
        let reported_directory = pane
            .active_item()
            .and_then(|item| item.downcast::<TerminalView>())
            .and_then(|terminal_view| {
                terminal_view
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .working_directory()
            });
        // SOLO: a terminal on the remote host reports no directory (see
        // `Terminal::working_directory`), so one of a remote project that
        // reports one runs on this computer: the new one does too, as a
        // local terminal does (in Solo's own directory, not a path of the
        // remote host's).
        let local_in_remote_project =
            reported_directory.is_some() && project.read(cx).is_via_remote_server();
        let working_directory =
            reported_directory.or_else(|| default_working_directory(workspace, cx));
        let is_zoomed = pane.is_zoomed();
        let terminal = project.update(cx, |project, cx| {
            if local_in_remote_project {
                project.create_local_terminal(cx)
            } else {
                project.create_terminal_shell(working_directory, cx)
            }
        });
        cx.spawn_in(window, async move |panel, cx| {
            let terminal = terminal.await.log_err()?;
            panel
                .update_in(cx, move |_, window, cx| {
                    let terminal_view = Box::new(cx.new(|cx| {
                        TerminalView::new(
                            terminal,
                            weak_workspace.clone(),
                            database_id,
                            project.downgrade(),
                            window,
                            cx,
                        )
                    }));
                    let pane = new_terminal_pane(weak_workspace, project, is_zoomed, window, cx);
                    pane.update(cx, |pane, cx| {
                        pane.add_item(terminal_view, true, true, None, window, cx);
                    });
                    Some(pane)
                })
                .ok()
                .flatten()
        })
    }

    fn new_pane_with_active_terminal(
        &mut self,
        clone: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Pane>>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        let workspace = workspace.read(cx);
        let database_id = workspace.database_id();
        let weak_workspace = self.workspace.clone();
        let project = workspace.project().clone();
        let active_pane = &self.active_pane;
        let terminal_view = if clone {
            active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
        } else {
            None
        };
        let working_directory = if clone {
            terminal_view
                .as_ref()
                .and_then(|terminal_view| {
                    terminal_view
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .working_directory()
                })
                .or_else(|| default_working_directory(workspace, cx))
        } else {
            default_working_directory(workspace, cx)
        };

        let is_zoomed = if clone {
            active_pane.read(cx).is_zoomed()
        } else {
            false
        };
        cx.spawn_in(window, async move |panel, cx| {
            let terminal = project
                .update(cx, |project, cx| match terminal_view {
                    Some(view) => project.clone_terminal(
                        &view.read(cx).terminal.clone(),
                        cx,
                        working_directory,
                    ),
                    None => project.create_terminal_shell(working_directory, cx),
                })
                .await
                .log_err()?;

            panel
                .update_in(cx, move |_, window, cx| {
                    let terminal_view = Box::new(cx.new(|cx| {
                        TerminalView::new(
                            terminal.clone(),
                            weak_workspace.clone(),
                            database_id,
                            project.downgrade(),
                            window,
                            cx,
                        )
                    }));
                    let pane = new_terminal_pane(weak_workspace, project, is_zoomed, window, cx);
                    pane.update(cx, |pane, cx| {
                        pane.add_item(terminal_view, true, true, None, window, cx);
                    });
                    Some(pane)
                })
                .ok()
                .flatten()
        })
    }

    pub fn open_terminal(
        workspace: &mut Workspace,
        action: &workspace::OpenTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(terminal_panel) = workspace.panel::<Self>(cx) else {
            return;
        };

        terminal_panel
            .update(cx, |panel, cx| {
                panel.add_terminal_shell(
                    action.local,
                    Some(action.working_directory.clone()),
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .detach_and_log_err(cx);
    }

    pub fn spawn_task(
        &mut self,
        task: &SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Err(anyhow!("failed to read workspace")));
        };

        let project = workspace.read(cx).project().read(cx);

        if project.is_via_collab() {
            return Task::ready(Err(anyhow!("cannot spawn tasks as a guest")));
        }

        let remote_client = project.remote_client();
        let is_windows = project.path_style(cx).is_windows();
        let remote_shell = remote_client
            .as_ref()
            .and_then(|remote_client| remote_client.read(cx).shell());

        let shell = if let Some(remote_shell) = remote_shell
            && task.shell == Shell::System
        {
            Shell::Program(remote_shell)
        } else {
            task.shell.clone()
        };

        let task = prepare_task_for_spawn(task, &shell, is_windows);

        if task.allow_concurrent_runs && task.use_new_terminal {
            return self.spawn_in_new_terminal(task, window, cx);
        }

        let mut terminals_for_task = self.terminals_for_task(&task.full_label, cx);
        let Some(existing) = terminals_for_task.pop() else {
            return self.spawn_in_new_terminal(task, window, cx);
        };

        let (existing_item_index, task_pane, existing_terminal) = existing;
        if task.allow_concurrent_runs {
            return self.replace_terminal(
                task,
                task_pane,
                existing_item_index,
                existing_terminal,
                window,
                cx,
            );
        }

        let (tx, rx) = oneshot::channel();

        self.deferred_tasks.insert(
            task.id.clone(),
            cx.spawn_in(window, async move |terminal_panel, cx| {
                wait_for_terminals_tasks(terminals_for_task, cx).await;
                let task = terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                    if task.use_new_terminal {
                        terminal_panel.spawn_in_new_terminal(task, window, cx)
                    } else {
                        terminal_panel.replace_terminal(
                            task,
                            task_pane,
                            existing_item_index,
                            existing_terminal,
                            window,
                            cx,
                        )
                    }
                });
                if let Ok(task) = task {
                    tx.send(task.await).ok();
                }
            }),
        );

        cx.spawn(async move |_, _| rx.await?)
    }

    fn spawn_in_new_terminal(
        &mut self,
        spawn_task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let reveal = spawn_task.reveal;
        let reveal_target = spawn_task.reveal_target;
        match reveal_target {
            RevealTarget::Center => self
                .workspace
                .update(cx, |workspace, cx| {
                    Self::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_task(spawn_task, cx)
                    })
                })
                .unwrap_or_else(|e| Task::ready(Err(e))),
            RevealTarget::Dock => self.add_terminal_task(spawn_task, reveal, window, cx),
        }
    }

    /// Create a new Terminal in the current working directory or the user's home directory
    fn new_terminal(
        workspace: &mut Workspace,
        action: &workspace::NewTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let center_pane = workspace.active_pane();
        let center_pane_has_focus = center_pane.focus_handle(cx).contains_focused(window, cx);
        let active_center_item_is_terminal = center_pane
            .read(cx)
            .active_item()
            .is_some_and(|item| item.downcast::<TerminalView>().is_some());

        if center_pane_has_focus && active_center_item_is_terminal {
            let working_directory = default_working_directory(workspace, cx);
            let local = action.local;
            Self::add_center_terminal(workspace, window, cx, move |project, cx| {
                if local {
                    project.create_local_terminal(cx)
                } else {
                    project.create_terminal_shell(working_directory, cx)
                }
            })
            .detach_and_log_err(cx);
            return;
        }

        let Some(terminal_panel) = workspace.panel::<Self>(cx) else {
            return;
        };

        terminal_panel
            .update(cx, |this, cx| {
                this.add_terminal_shell(
                    action.local,
                    default_working_directory(workspace, cx),
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .detach_and_log_err(cx);
    }

    fn terminals_for_task(
        &self,
        label: &str,
        cx: &mut App,
    ) -> Vec<(usize, Entity<Pane>, Entity<TerminalView>)> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };

        let pane_terminal_views = |pane: Entity<Pane>| {
            pane.read(cx)
                .items()
                .enumerate()
                .filter_map(|(index, item)| Some((index, item.act_as::<TerminalView>(cx)?)))
                .filter_map(|(index, terminal_view)| {
                    let task_state = terminal_view.read(cx).terminal().read(cx).task()?;
                    if &task_state.spawned_task.full_label == label {
                        Some((index, terminal_view))
                    } else {
                        None
                    }
                })
                .map(move |(index, terminal_view)| (index, pane.clone(), terminal_view))
        };

        self.center
            .panes()
            .into_iter()
            .cloned()
            .flat_map(pane_terminal_views)
            .chain(
                workspace
                    .read(cx)
                    .panes()
                    .iter()
                    .cloned()
                    .flat_map(pane_terminal_views),
            )
            .sorted_by_key(|(_, _, terminal_view)| terminal_view.entity_id())
            .collect()
    }

    fn activate_terminal_view(
        &self,
        pane: &Entity<Pane>,
        item_index: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        pane.update(cx, |pane, cx| {
            pane.activate_item(item_index, true, focus, window, cx)
        })
    }

    pub fn add_center_terminal(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
        create_terminal: impl FnOnce(
            &mut Project,
            &mut Context<Project>,
        ) -> Task<Result<Entity<Terminal>>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        if !is_enabled_in_workspace(workspace, cx) {
            return Task::ready(Err(anyhow!(
                "terminal not yet supported for remote projects"
            )));
        }
        let project = workspace.project().downgrade();
        cx.spawn_in(window, async move |workspace, cx| {
            let terminal = project.update(cx, create_terminal)?.await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.weak_handle(),
                        workspace.database_id(),
                        workspace.project().downgrade(),
                        window,
                        cx,
                    )
                });
                // Don't steal focus from an open modal (e.g. the command palette):
                // a background terminal can finish starting up after the user has
                // moved on, and focusing it would dismiss whatever they opened.
                let focus_item = !workspace.has_active_modal(window, cx);
                workspace.add_item_to_active_pane(
                    Box::new(terminal_view),
                    None,
                    focus_item,
                    window,
                    cx,
                );
            })?;
            Ok(terminal.downgrade())
        })
    }

    pub fn add_terminal_task(
        &mut self,
        task: SpawnInTerminal,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let workspace = self.workspace.clone();
        self.spawn_pending_terminal(window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for remote projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = project
                .update(cx, |project, cx| project.create_terminal_task(task, cx))
                .await?;
            let pane = terminal_panel
                .read_with(cx, |terminal_panel, _| terminal_panel.active_pane.clone())?;
            workspace.update_in(cx, |workspace, window, cx| {
                let terminal_view = Box::new(cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.weak_handle(),
                        workspace.database_id(),
                        workspace.project().downgrade(),
                        window,
                        cx,
                    )
                }));

                let take_focus = reveal_strategy == RevealStrategy::Always
                    && !workspace.has_active_modal(window, cx);
                match reveal_strategy {
                    RevealStrategy::Always if take_focus => {
                        workspace.focus_panel::<Self>(window, cx);
                    }
                    RevealStrategy::Always | RevealStrategy::NoFocus => {
                        workspace.open_panel::<Self>(window, cx);
                    }
                    RevealStrategy::Never => {}
                }

                pane.update(cx, |pane, cx| {
                    pane.add_item(terminal_view, true, take_focus, None, window, cx);
                });

                terminal.downgrade()
            })
        })
    }

    pub(crate) fn add_terminal_shell(
        &mut self,
        force_local: bool,
        cwd: Option<PathBuf>,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let workspace = self.workspace.clone();
        self.spawn_pending_terminal(window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for collaborative projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = if force_local {
                project
                    .update(cx, |project, cx| project.create_local_terminal(cx))
                    .await
            } else {
                project
                    .update(cx, |project, cx| project.create_terminal_shell(cwd, cx))
                    .await
            };

            let pane = terminal_panel
                .read_with(cx, |terminal_panel, _| terminal_panel.active_pane.clone())?;
            match terminal {
                Ok(terminal) => workspace.update_in(cx, |workspace, window, cx| {
                    let terminal_view = Box::new(cx.new(|cx| {
                        TerminalView::new(
                            terminal.clone(),
                            workspace.weak_handle(),
                            workspace.database_id(),
                            workspace.project().downgrade(),
                            window,
                            cx,
                        )
                    }));

                    let take_focus = reveal_strategy == RevealStrategy::Always
                        && !workspace.has_active_modal(window, cx);
                    match reveal_strategy {
                        RevealStrategy::Always if take_focus => {
                            workspace.focus_panel::<Self>(window, cx);
                        }
                        RevealStrategy::Always | RevealStrategy::NoFocus => {
                            workspace.open_panel::<Self>(window, cx);
                        }
                        RevealStrategy::Never => {}
                    }

                    pane.update(cx, |pane, cx| {
                        pane.add_item(terminal_view, true, take_focus, None, window, cx);
                    });

                    terminal.downgrade()
                }),
                Err(error) => {
                    pane.update_in(cx, |pane, window, cx| {
                        let focus = pane.has_focus(window, cx);
                        let failed_to_spawn = cx.new(|cx| FailedToSpawnTerminal {
                            error: error.to_string(),
                            focus_handle: cx.focus_handle(),
                        });
                        pane.add_item(Box::new(failed_to_spawn), true, focus, None, window, cx);
                    })?;
                    Err(error)
                }
            }
        })
    }

    fn spawn_pending_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        create_terminal: impl AsyncFnOnce(
            WeakEntity<Self>,
            &mut AsyncWindowContext,
        ) -> Result<WeakEntity<Terminal>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        self.pending_terminals_to_add += 1;
        cx.notify();
        let decrement_when_cancelled = defer({
            let terminal_panel = cx.weak_entity();
            let cx = cx.to_async();
            move || {
                cx.spawn(async move |cx| {
                    terminal_panel
                        .update(cx, |terminal_panel, cx| {
                            terminal_panel.finish_pending_terminal(cx)
                        })
                        .ok();
                })
                .detach();
            }
        });
        cx.spawn_in(window, async move |terminal_panel, cx| {
            let result = create_terminal(terminal_panel.clone(), cx).await;
            decrement_when_cancelled.abort();
            terminal_panel
                .update(cx, |terminal_panel, cx| {
                    terminal_panel.finish_pending_terminal(cx);
                    if result.is_ok() {
                        terminal_panel.serialize(cx);
                    }
                })
                .ok();
            result
        })
    }

    fn finish_pending_terminal(&mut self, cx: &mut Context<Self>) {
        self.pending_terminals_to_add = self.pending_terminals_to_add.saturating_sub(1);
        cx.notify();
    }

    /// SOLO: the pane a terminal moved here from another tab joins: the active
    /// one when it holds terminals, else the first that does, so it becomes
    /// another tab next to them rather than a pane of its own.
    pub(crate) fn pane_for_moved_terminal(&self, cx: &App) -> Entity<Pane> {
        if self.active_pane.read(cx).items_len() > 0 {
            return self.active_pane.clone();
        }
        self.center
            .panes()
            .into_iter()
            .find(|pane| pane.read(cx).items_len() > 0)
            .unwrap_or(&self.active_pane)
            .clone()
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        if self.restoring {
            return;
        }
        let Some(serialization_key) = self
            .workspace
            .read_with(cx, |workspace, _| {
                TerminalPanel::serialization_key(workspace)
            })
            .ok()
            .flatten()
        else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        self.pending_serialization = cx.spawn(async move |terminal_panel, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let terminal_panel = terminal_panel.upgrade()?;
            let items = terminal_panel.update(cx, |terminal_panel, cx| {
                SerializedItems::WithSplits(serialize_pane_group(
                    &terminal_panel.center,
                    &terminal_panel.active_pane,
                    cx,
                ))
            });
            cx.background_spawn(
                async move {
                    kvp.write_kvp(
                        serialization_key,
                        serde_json::to_string(&SerializedTerminalPanel {
                            items,
                            active_item_id: None,
                        })?,
                    )
                    .await?;
                    anyhow::Ok(())
                }
                .log_err(),
            )
            .await;
            Some(())
        });
    }

    fn replace_terminal(
        &self,
        spawn_task: SpawnInTerminal,
        task_pane: Entity<Pane>,
        terminal_item_index: usize,
        terminal_to_replace: Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let reveal = spawn_task.reveal;
        let task_workspace = self.workspace.clone();
        cx.spawn_in(window, async move |terminal_panel, cx| {
            let project = terminal_panel.update(cx, |this, cx| {
                this.workspace
                    .update(cx, |workspace, _| workspace.project().clone())
            })??;
            let new_terminal = project
                .update(cx, |project, cx| {
                    project.create_terminal_task(spawn_task, cx)
                })
                .await?;
            terminal_to_replace.update_in(cx, |terminal_to_replace, window, cx| {
                terminal_to_replace.set_terminal(new_terminal.clone(), window, cx);
            })?;

            let reveal_target = terminal_panel.update(cx, |panel, _| {
                if panel.center.panes().iter().any(|p| **p == task_pane) {
                    RevealTarget::Dock
                } else {
                    RevealTarget::Center
                }
            })?;

            match reveal {
                RevealStrategy::Always => match reveal_target {
                    RevealTarget::Center => {
                        task_workspace.update_in(cx, |workspace, window, cx| {
                            let did_activate = workspace.activate_item(
                                &terminal_to_replace,
                                true,
                                true,
                                window,
                                cx,
                            );

                            anyhow::ensure!(did_activate, "Failed to retrieve terminal pane");

                            anyhow::Ok(())
                        })??;
                    }
                    RevealTarget::Dock => {
                        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.activate_terminal_view(
                                &task_pane,
                                terminal_item_index,
                                true,
                                window,
                                cx,
                            )
                        })?;

                        cx.spawn(async move |cx| {
                            task_workspace
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.focus_panel::<Self>(window, cx)
                                })
                                .ok()
                        })
                        .detach();
                    }
                },
                RevealStrategy::NoFocus => match reveal_target {
                    RevealTarget::Center => {
                        task_workspace.update_in(cx, |workspace, window, cx| {
                            workspace.active_pane().focus_handle(cx).focus(window, cx);
                        })?;
                    }
                    RevealTarget::Dock => {
                        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.activate_terminal_view(
                                &task_pane,
                                terminal_item_index,
                                false,
                                window,
                                cx,
                            )
                        })?;

                        cx.spawn(async move |cx| {
                            task_workspace
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.open_panel::<Self>(window, cx)
                                })
                                .ok()
                        })
                        .detach();
                    }
                },
                RevealStrategy::Never => {}
            }

            Ok(new_terminal.downgrade())
        })
    }

    fn has_no_terminals(&self, cx: &App) -> bool {
        self.active_pane.read(cx).items_len() == 0 && self.pending_terminals_to_add == 0
    }

    pub fn assistant_enabled(&self) -> bool {
        self.assistant_enabled
    }

    /// Returns all panes in the terminal panel.
    pub fn panes(&self) -> Vec<&Entity<Pane>> {
        self.center.panes()
    }

    /// Returns all non-empty terminal selections from all terminal views in all panes.
    pub fn terminal_selections(&self, cx: &App) -> Vec<String> {
        self.center
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx).items().filter_map(|item| {
                    let terminal_view = item.downcast::<crate::TerminalView>()?;
                    terminal_view
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .last_content
                        .selection_text
                        .clone()
                        .filter(|text| !text.is_empty())
                })
            })
            .collect()
    }

    fn is_enabled(&self, cx: &App) -> bool {
        self.workspace
            .upgrade()
            .is_some_and(|workspace| is_enabled_in_workspace(workspace.read(cx), cx))
    }

    fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self
            .center
            .find_pane_in_direction(&self.active_pane, direction, cx)
        {
            window.focus(&pane.focus_handle(cx), cx);
        } else {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.activate_pane_in_direction(direction, window, cx)
                })
                .ok();
        }
    }

    fn swap_pane_in_direction(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if let Some(to) = self
            .center
            .find_pane_in_direction(&self.active_pane, direction, cx)
            .cloned()
        {
            self.center.swap(&self.active_pane, &to, cx);
            cx.notify();
        }
    }

    fn move_pane_to_border(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if self
            .center
            .move_to_border(&self.active_pane, direction, cx)
            .unwrap()
        {
            cx.notify();
        }
    }
}

/// Prepares a `SpawnInTerminal` by computing the command, args, and command_label
/// based on the shell configuration. This is a pure function that can be tested
/// without spawning actual terminals.
pub fn prepare_task_for_spawn(
    task: &SpawnInTerminal,
    shell: &Shell,
    is_windows: bool,
) -> SpawnInTerminal {
    let builder = ShellBuilder::new(shell, is_windows);
    let command_label = builder.command_label(task.command.as_deref().unwrap_or(""));
    let (command, args) = builder.build_no_quote(task.command.clone(), &task.args);

    SpawnInTerminal {
        command_label,
        command: Some(command),
        args,
        ..task.clone()
    }
}

fn is_enabled_in_workspace(workspace: &Workspace, cx: &App) -> bool {
    workspace.project().read(cx).supports_terminal(cx)
}

pub fn new_terminal_pane(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    zoomed: bool,
    window: &mut Window,
    cx: &mut Context<TerminalPanel>,
) -> Entity<Pane> {
    let terminal_panel = cx.entity();
    let pane = cx.new(|cx| {
        let mut pane = Pane::new(
            workspace.clone(),
            project.clone(),
            Default::default(),
            None,
            workspace::NewTerminal::default().boxed_clone(),
            false,
            window,
            cx,
        );
        pane.set_zoomed(zoomed, cx);
        pane.set_can_navigate(false, cx);
        pane.display_nav_history_buttons(None);
        pane.set_should_display_tab_bar(|_, _| true);
        pane.set_zoom_out_on_close(false);
        // SOLO: the terminal's "+", split and zoom buttons, whatever made the
        // pane.
        set_terminal_tab_bar_buttons(&mut pane, terminal_panel.downgrade(), cx);

        let split_closure_terminal_panel = terminal_panel.downgrade();
        pane.set_can_split(Some(Arc::new(move |pane, dragged_item, _window, cx| {
            if let Some(tab) = dragged_item.downcast_ref::<DraggedTab>() {
                let is_current_pane = tab.pane == cx.entity();
                let Some(can_drag_away) = split_closure_terminal_panel
                    .read_with(cx, |terminal_panel, _| {
                        let current_panes = terminal_panel.center.panes();
                        !current_panes.contains(&&tab.pane)
                            || current_panes.len() > 1
                            || (!is_current_pane || pane.items_len() > 1)
                    })
                    .ok()
                else {
                    return false;
                };
                if can_drag_away {
                    let item = if is_current_pane {
                        pane.item_for_index(tab.ix)
                    } else {
                        tab.pane.read(cx).item_for_index(tab.ix)
                    };
                    if let Some(item) = item {
                        return item.downcast::<TerminalView>().is_some();
                    }
                }
            }
            false
        })));

        let toolbar = pane.toolbar().clone();
        if let Some(callbacks) = cx.try_global::<workspace::PaneSearchBarCallbacks>() {
            let languages = Some(project.read(cx).languages().clone());
            (callbacks.setup_search_bar)(languages, &toolbar, window, cx);
        }
        let breadcrumbs = cx.new(|_| Breadcrumbs::new());
        toolbar.update(cx, |toolbar, cx| {
            toolbar.add_item(breadcrumbs, window, cx);
        });

        pane
    });

    cx.subscribe_in(&pane, window, TerminalPanel::handle_pane_event)
        .detach();
    cx.observe(&pane, |_, _, cx| cx.notify()).detach();

    pane
}

async fn wait_for_terminals_tasks(
    terminals_for_task: Vec<(usize, Entity<Pane>, Entity<TerminalView>)>,
    cx: &mut AsyncApp,
) {
    let pending_tasks = terminals_for_task.iter().map(|(_, _, terminal)| {
        terminal.update(cx, |terminal_view, cx| {
            terminal_view
                .terminal()
                .update(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
        })
    });
    join_all(pending_tasks).await;
}

struct FailedToSpawnTerminal {
    error: String,
    focus_handle: FocusHandle,
}

impl Focusable for FailedToSpawnTerminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FailedToSpawnTerminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popover_menu = PopoverMenu::new("settings-popover")
            .trigger(
                IconButton::new("icon-button-popover", IconName::ChevronDown)
                    .icon_size(IconSize::XSmall),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |context_menu, _, _| {
                    context_menu
                        .action("Open Settings", solo_actions::OpenSettings.boxed_clone())
                        .action(
                            "Edit settings.json",
                            solo_actions::OpenSettingsFile.boxed_clone(),
                        )
                }))
            })
            .anchor(Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(2.0),
            });

        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .p_4()
            .items_center()
            .justify_center()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .max_w_112()
                    .items_center()
                    .justify_center()
                    .text_center()
                    .child(Label::new("Failed to spawn terminal"))
                    .child(
                        Label::new(self.error.to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .mb_4(),
                    )
                    .child(SplitButton::new(
                        ButtonLike::new("open-settings-ui")
                            .child(Label::new("Edit Settings").size(LabelSize::Small))
                            .on_click(|_, window, cx| {
                                window
                                    .dispatch_action(solo_actions::OpenSettings.boxed_clone(), cx);
                            }),
                        popover_menu.into_any_element(),
                    )),
            )
    }
}

impl EventEmitter<()> for FailedToSpawnTerminal {}

impl workspace::Item for FailedToSpawnTerminal {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        SharedString::new_static("Failed to spawn terminal")
    }
}

impl EventEmitter<PanelEvent> for TerminalPanel {}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let registrar = cx
            .try_global::<workspace::PaneSearchBarCallbacks>()
            .map(|callbacks| {
                (callbacks.wrap_div_with_search_actions)(div(), self.active_pane.clone())
            })
            .unwrap_or_else(div);
        let no_items_in_panes = self
            .center
            .panes()
            .into_iter()
            .all(|pane| pane.read(cx).items_len() == 0);
        let waiting_for_terminals = self.restoring || self.pending_terminals_to_add > 0;
        let restoring_placeholder = (waiting_for_terminals && no_items_in_panes).then(|| {
            let label = if self.restoring {
                "Restoring terminals…"
            } else {
                "Starting terminal…"
            };
            h_flex()
                .absolute()
                .inset_0()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::ArrowCircle)
                        .color(Color::Muted)
                        .size(IconSize::Small)
                        .with_rotate_animation(2),
                )
                .child(Label::new(label).color(Color::Muted))
        });
        // SOLO
        let empty_state = self
            .shows_empty_state(window, cx)
            .then(|| self.render_empty_state(cx));
        self.workspace
            .update(cx, |workspace, cx| {
                registrar
                    .track_focus(&self.focus_handle)
                    .size_full()
                    .relative()
                    .child(self.center.render(
                        workspace.zoomed_item(),
                        None,
                        &workspace::PaneRenderContext {
                            follower_states: &HashMap::default(),
                            active_call: workspace.active_call(),
                            active_pane: &self.active_pane,
                            app_state: workspace.app_state(),
                            project: workspace.project(),
                            workspace: &workspace.weak_handle(),
                        },
                        window,
                        cx,
                    ))
                    .children(restoring_placeholder)
                    .children(empty_state)
            })
            .ok()
            .map(|div| {
                div.on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneLeft, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Left, window, cx);
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneRight, window, cx| {
                        terminal_panel.activate_pane_in_direction(
                            SplitDirection::Right,
                            window,
                            cx,
                        );
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneUp, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Up, window, cx);
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneDown, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Down, window, cx);
                    })
                })
                .on_action(
                    cx.listener(|terminal_panel, _action: &ActivateNextPane, window, cx| {
                        let panes = terminal_panel.center.panes();
                        if let Some(ix) = panes
                            .iter()
                            .position(|pane| **pane == terminal_panel.active_pane)
                        {
                            let next_ix = (ix + 1) % panes.len();
                            window.focus(&panes[next_ix].focus_handle(cx), cx);
                        }
                    }),
                )
                .on_action(cx.listener(
                    |terminal_panel, _action: &ActivatePreviousPane, window, cx| {
                        let panes = terminal_panel.center.panes();
                        if let Some(ix) = panes
                            .iter()
                            .position(|pane| **pane == terminal_panel.active_pane)
                        {
                            let prev_ix = cmp::min(ix.wrapping_sub(1), panes.len() - 1);
                            window.focus(&panes[prev_ix].focus_handle(cx), cx);
                        }
                    },
                ))
                .on_action(
                    cx.listener(|terminal_panel, action: &ActivatePane, window, cx| {
                        let panes = terminal_panel.center.panes();
                        if let Some(&pane) = panes.get(action.0) {
                            window.focus(&pane.read(cx).focus_handle(cx), cx);
                        } else {
                            let future =
                                terminal_panel.new_pane_with_active_terminal(true, window, cx);
                            cx.spawn_in(window, async move |terminal_panel, cx| {
                                if let Some(new_pane) = future.await {
                                    _ = terminal_panel.update_in(
                                        cx,
                                        |terminal_panel, window, cx| {
                                            terminal_panel.center.split(
                                                &terminal_panel.active_pane,
                                                &new_pane,
                                                SplitDirection::Right,
                                                cx,
                                            );
                                            let new_pane = new_pane.read(cx);
                                            window.focus(&new_pane.focus_handle(cx), cx);
                                        },
                                    );
                                }
                            })
                            .detach();
                        }
                    }),
                )
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneLeft, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Left, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneRight, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Right, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneUp, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Up, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneDown, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Down, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneLeft, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Left, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneRight, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Right, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneUp, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Up, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneDown, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Down, cx);
                }))
                .on_action(
                    cx.listener(|terminal_panel, action: &MoveItemToPane, window, cx| {
                        let Some(&target_pane) =
                            terminal_panel.center.panes().get(action.destination)
                        else {
                            return;
                        };
                        move_active_item(
                            &terminal_panel.active_pane,
                            target_pane,
                            action.focus,
                            true,
                            window,
                            cx,
                        );
                    }),
                )
                .on_action(cx.listener(
                    |terminal_panel, action: &MoveItemToPaneInDirection, window, cx| {
                        let source_pane = &terminal_panel.active_pane;
                        if let Some(destination_pane) = terminal_panel
                            .center
                            .find_pane_in_direction(source_pane, action.direction, cx)
                        {
                            move_active_item(
                                source_pane,
                                destination_pane,
                                action.focus,
                                true,
                                window,
                                cx,
                            );
                        };
                    },
                ))
            })
            .unwrap_or_else(|| div())
    }
}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for TerminalPanel {
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_pane.focus_handle(cx)
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        TerminalSettings::get_global(cx).dock.into()
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn starts_open(&self, _: &Window, cx: &App) -> bool {
        TerminalSettings::get_global(cx).starts_open
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left => TerminalDockPosition::Left,
                DockPosition::Bottom => TerminalDockPosition::Bottom,
                DockPosition::Right => TerminalDockPosition::Right,
            };
            settings.terminal.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = TerminalSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => settings.default_width,
            DockPosition::Bottom => settings.default_height,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, cx: &App) -> bool {
        TerminalSettings::get_global(cx).flexible
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.terminal.get_or_insert_default().flexible = Some(flexible);
        });
    }

    fn is_zoomed(&self, _window: &Window, cx: &App) -> bool {
        self.active_pane.read(cx).is_zoomed()
    }

    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        for pane in self.center.panes() {
            pane.update(cx, |pane, cx| {
                pane.set_zoomed(zoomed, cx);
            })
        }
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let old_active = self.active;
        self.active = active;
        if !active || old_active == active || self.restoring || !self.has_no_terminals(cx) {
            return;
        }
        cx.defer_in(window, |this, window, cx| {
            let Ok(kind) = this
                .workspace
                .update(cx, |workspace, cx| default_working_directory(workspace, cx))
            else {
                return;
            };

            this.add_terminal_shell(false, kind, RevealStrategy::Always, window, cx)
                .detach_and_log_err(cx)
        })
    }

    fn icon_label(&self, _window: &Window, cx: &App) -> Option<String> {
        if !TerminalSettings::get_global(cx).show_count_badge {
            return None;
        }
        let count = self
            .center
            .panes()
            .into_iter()
            .map(|pane| pane.read(cx).items_len())
            .sum::<usize>();
        if count == 0 {
            None
        } else {
            Some(count.to_string())
        }
    }

    fn persistent_name() -> &'static str {
        "TerminalPanel"
    }

    fn panel_key() -> &'static str {
        TERMINAL_PANEL_KEY
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        if (self.is_enabled(cx) || !self.has_no_terminals(cx))
            && TerminalSettings::get_global(cx).button
        {
            Some(IconName::TerminalAlt)
        } else {
            None
        }
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Terminal Panel")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(Toggle)
    }

    fn pane(&self) -> Option<Entity<Pane>> {
        Some(self.active_pane.clone())
    }

    fn panes(&self) -> Vec<Entity<Pane>> {
        self.center.panes().into_iter().cloned().collect()
    }

    fn activation_priority(&self) -> u32 {
        2
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.terminal.get_or_insert_default().button = Some(false);
        }))
    }
}

struct TerminalProvider(Entity<TerminalPanel>);

impl workspace::TerminalProvider for TerminalProvider {
    fn spawn(
        &self,
        task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        let terminal_panel = self.0.clone();
        window.spawn(cx, async move |cx| {
            let terminal = terminal_panel
                .update_in(cx, |terminal_panel, window, cx| {
                    terminal_panel.spawn_task(&task, window, cx)
                })
                .ok()?
                .await;
            match terminal {
                Ok(terminal) => {
                    let exit_status = terminal
                        .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
                        .ok()?
                        .await?;
                    Some(Ok(exit_status))
                }
                Err(e) => Some(Err(e)),
            }
        })
    }
}

#[derive(IntoElement)]
struct InlineAssistTabBarButton {
    focus_handle: FocusHandle,
}

impl RenderOnce for InlineAssistTabBarButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let focus_handle = self.focus_handle;
        IconButton::new("terminal_inline_assistant", IconName::ZedAssistant)
            .icon_size(IconSize::Small)
            .on_click({
                let focus_handle = focus_handle.clone();
                move |_, window, cx| {
                    focus_handle.dispatch_action(&InlineAssist::default(), window, cx);
                }
            })
            .tooltip(move |_window, cx| {
                Tooltip::for_action_in("Inline Assist", &InlineAssist::default(), &focus_handle, cx)
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, num::NonZero, rc::Rc};

    use picker::PickerDelegate as _;

    use super::*;
    use crate::persistence::{SerializedAxis, SerializedPane, SerializedPaneGroup};
    use gpui::{Modifiers, TestAppContext, UpdateGlobal as _, VisualTestContext};
    use pretty_assertions::assert_eq;
    use project::FakeFs;
    use settings::SettingsStore;
    use workspace::{Member, MultiWorkspace, SaveIntent, WorkspaceId};

    #[test]
    fn test_prepare_empty_task() {
        let input = SpawnInTerminal::default();
        let shell = Shell::System;

        let result = prepare_task_for_spawn(&input, &shell, false);

        let expected_shell = util::get_system_shell();
        assert_eq!(result.env, HashMap::default());
        assert_eq!(result.cwd, None);
        assert_eq!(result.shell, Shell::System);
        assert_eq!(
            result.command,
            Some(expected_shell.clone()),
            "Empty tasks should spawn a -i shell"
        );
        assert_eq!(result.args, Vec::<String>::new());
        assert_eq!(
            result.command_label, expected_shell,
            "We show the shell launch for empty commands"
        );
    }

    #[gpui::test]
    async fn test_bypass_max_tabs_limit(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        set_max_tabs(cx, Some(3));

        for _ in 0..5 {
            let task = window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                    })
                })
                .unwrap();
            task.await.unwrap();
        }

        cx.run_until_parked();

        let item_count =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        assert_eq!(
            item_count, 5,
            "Terminal panel should bypass max_tabs limit and have all 5 terminals"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_prepare_script_like_task() {
        let user_command = r#"REPO_URL=$(git remote get-url origin | sed -e \"s/^git@\\(.*\\):\\(.*\\)\\.git$/https:\\/\\/\\1\\/\\2/\"); COMMIT_SHA=$(git log -1 --format=\"%H\" -- \"${ZED_RELATIVE_FILE}\"); echo \"${REPO_URL}/blob/${COMMIT_SHA}/${ZED_RELATIVE_FILE}#L${ZED_ROW}-$(echo $(($(wc -l <<< \"$ZED_SELECTED_TEXT\") + $ZED_ROW - 1)))\" | xclip -selection clipboard"#.to_string();
        let expected_cwd = PathBuf::from("/some/work");

        let input = SpawnInTerminal {
            command: Some(user_command.clone()),
            cwd: Some(expected_cwd.clone()),
            ..SpawnInTerminal::default()
        };
        let shell = Shell::System;

        let result = prepare_task_for_spawn(&input, &shell, false);

        let system_shell = util::get_system_shell();
        assert_eq!(result.env, HashMap::default());
        assert_eq!(result.cwd, Some(expected_cwd));
        assert_eq!(result.shell, Shell::System);
        assert_eq!(result.command, Some(system_shell.clone()));
        assert_eq!(
            result.args,
            vec!["-i".to_string(), "-c".to_string(), user_command.clone()],
            "User command should have been moved into the arguments, as we're spawning a new -i shell",
        );
        assert_eq!(
            result.command_label,
            format!(
                "{system_shell} {interactive}-c '{user_command}'",
                interactive = if cfg!(windows) { "" } else { "-i " }
            ),
            "We want to show to the user the entire command spawned"
        );
    }

    #[gpui::test]
    async fn renders_error_if_default_shell_fails(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().project.shell =
                        Some(settings::Shell::Program("__nonexistent_shell__".to_owned()));
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap_err();

        window_handle
            .update(cx, |_, _, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        terminal_panel
                            .active_pane
                            .read(cx)
                            .items()
                            .any(|item| item.downcast::<FailedToSpawnTerminal>().is_some()),
                        "should spawn `FailedToSpawnTerminal` pane"
                    );
                    assert_eq!(terminal_panel.pending_terminals_to_add, 0);
                })
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_failed_task_spawn_does_not_leak_pending_terminal_count(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_task(
                        SpawnInTerminal {
                            command: Some("__nonexistent_program__".to_owned()),
                            ..SpawnInTerminal::default()
                        },
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap_err();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
            assert_eq!(terminal_panel.active_pane.read(cx).items_len(), 0);
        });
    }

    #[gpui::test]
    async fn test_pending_terminal_count_tracks_spawn_lifecycle(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let task = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    let task =
                        terminal_panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx);
                    assert_eq!(
                        terminal_panel.pending_terminals_to_add, 1,
                        "pending count should be incremented synchronously to avoid double default terminal spawns"
                    );
                    assert!(!terminal_panel.has_no_terminals(cx));
                    task
                })
            })
            .unwrap();
        task.await.unwrap();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
            assert_eq!(terminal_panel.active_pane.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_pending_terminal_count_resets_when_spawn_cancelled(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    let task = terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    );
                    assert_eq!(terminal_panel.pending_terminals_to_add, 1);
                    drop(task);
                })
            })
            .unwrap();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, _| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
        });
    }

    #[gpui::test]
    async fn test_load_without_serialized_state_does_not_persist_empty_state(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let serialization_key = window_handle
            .update(cx, |multi_workspace, _, cx| {
                TerminalPanel::serialization_key(multi_workspace.workspace().read(cx)).unwrap()
            })
            .unwrap();

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().downgrade();
                window.spawn(cx, async move |cx| {
                    TerminalPanel::load(workspace, cx.clone()).await
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();

        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert!(!terminal_panel.restoring);
            assert_eq!(terminal_panel.active_pane.read(cx).items_len(), 0);
        });
        let serialized_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert_eq!(serialized_state, None);
    }

    #[gpui::test]
    async fn test_terminal_added_during_restore_is_serialized_after_restore(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let serialization_key = window_handle
            .update(cx, |multi_workspace, _, cx| {
                TerminalPanel::serialization_key(multi_workspace.workspace().read(cx)).unwrap()
            })
            .unwrap();

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.restoring = true;
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let suppressed_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert_eq!(
            suppressed_state, None,
            "serialization should stay suppressed while the panel is restoring"
        );

        let default_shell_task = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.finish_restoration(false, window, cx)
                })
            })
            .unwrap();
        assert!(
            default_shell_task.is_none(),
            "no default terminal should spawn when a terminal already exists"
        );

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let serialized_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert!(
            serialized_state.is_some(),
            "terminal added during restore must be serialized once restoration finishes"
        );
    }

    #[gpui::test]
    async fn test_legacy_serialized_restore_keeps_interim_terminal_active(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let interim_item_id = terminal_panel.read_with(cx, |terminal_panel, cx| {
            let pane = terminal_panel.active_pane.read(cx);
            assert_eq!(pane.items_len(), 1);
            pane.active_item().unwrap().item_id()
        });

        let restored_items = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    SerializedTerminalPanel {
                        items: SerializedItems::NoSplits(vec![12345]),
                        active_item_id: Some(12345),
                    },
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(restored_items, 1);
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            let pane = terminal_panel.active_pane.read(cx);
            assert_eq!(pane.items_len(), 2);
            assert_eq!(
                pane.active_item().map(|item| item.item_id()),
                Some(interim_item_id),
                "interim terminal must stay active after a legacy format restore"
            );
        });
    }

    #[gpui::test]
    async fn test_split_restore_grafts_interim_pane(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let interim_pane =
            terminal_panel.read_with(cx, |terminal_panel, _| terminal_panel.active_pane.clone());

        let restored_items = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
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
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(restored_items, 1);
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            let panes = terminal_panel.center.panes();
            assert_eq!(
                panes.len(),
                2,
                "both the restored pane and the interim pane must survive"
            );
            let interim_panes_kept = panes.iter().filter(|pane| **pane == &interim_pane).count();
            assert_eq!(
                interim_panes_kept, 1,
                "interim pane must be grafted into the restored center"
            );
            assert_eq!(interim_pane.read(cx).items_len(), 1);
            assert_ne!(
                terminal_panel.active_pane, interim_pane,
                "unfocused interim pane must not become the active pane"
            );
        });
    }

    /// SOLO: the agents the machine is taken to have.
    fn set_installed(commands: &[&str], npm_found: bool, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            AgentInventory::global(cx).update(cx, |inventory, cx| {
                inventory.set_installed_for_test(commands, npm_found);
                cx.notify();
            })
        });
        cx.run_until_parked();
    }

    /// SOLO: what the "+" of `pane` offers, as the user opens it: the pane
    /// focused, its tab bar drawn, the button's menu shown.
    fn new_menu_labels(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> Vec<String> {
        pane.update_in(cx, |pane, window, cx| {
            window.focus(&pane.focus_handle(cx), cx)
        });
        cx.run_until_parked();
        let handle = pane.read_with(cx, |pane, _| pane.new_item_context_menu_handle.clone());
        cx.update(|window, cx| handle.show(window, cx));
        cx.run_until_parked();
        let labels = handle
            .menu()
            .map(|menu| {
                menu.read_with(cx, |menu, _| {
                    menu.entry_labels()
                        .into_iter()
                        .map(|label| label.to_string())
                        .collect()
                })
            })
            .unwrap_or_default();
        cx.update(|_, cx| handle.hide(cx));
        cx.run_until_parked();
        labels
    }

    /// SOLO: the terminal pane's "+" menu, in English or Chinese.
    fn assert_terminal_menus(
        panel: &Entity<TerminalPanel>,
        assistant: bool,
        cx: &mut VisualTestContext,
    ) {
        let panes: Vec<_> = panel.read_with(cx, |panel, _| {
            panel.center.panes().into_iter().cloned().collect()
        });
        let installed: Vec<String> = cx.update(|_, cx| {
            AgentInventory::global(cx)
                .read(cx)
                .installed()
                .iter()
                .map(|agent| agent.spec.name.to_string())
                .collect()
        });
        for (ix, pane) in panes.iter().enumerate() {
            let labels = new_menu_labels(pane, cx);
            let mut expected = vec!["New Terminal".to_string()];
            expected.extend(installed.clone());
            expected.extend([
                util::i18n::tr("New Terminal in New Worktree…", "在新工作树中新建终端…")
                    .to_string(),
                util::i18n::tr("Run Workflow…", "运行工作流…").to_string(),
                util::i18n::tr("Install Agents…", "安装 agent…").to_string(),
            ]);
            assert_eq!(
                labels,
                expected,
                "the + of terminal pane {ix} of {}",
                panes.len()
            );
            // Focused again: the menu took the focus.
            pane.update_in(cx, |pane, window, cx| {
                window.focus(&pane.focus_handle(cx), cx)
            });
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds("ICON-ZedAssistant").is_some(),
                assistant,
                "the inline assist button of terminal pane {ix}"
            );
        }
    }

    /// SOLO: how AI is set up when the panel is restored.
    #[derive(Clone, Copy, Debug)]
    enum Assistant {
        /// No model: nothing ever tells the panel (the default).
        NeverSet,
        /// AI off, or the model gone: told it's not available.
        Disabled,
        /// A model: told it's available, before the panel restores.
        Enabled,
    }

    /// SOLO: restores a panel of `items`, as Solo does when it starts.
    async fn restore_panel(
        items: SerializedItems,
        assistant: Assistant,
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<MultiWorkspace>, Entity<TerminalPanel>) {
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        match assistant {
            Assistant::NeverSet => {}
            Assistant::Disabled => {
                terminal_panel.update(cx, |panel, cx| panel.set_assistant_enabled(false, cx))
            }
            Assistant::Enabled => {
                terminal_panel.update(cx, |panel, cx| panel.set_assistant_enabled(true, cx))
            }
        }
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    SerializedTerminalPanel {
                        items,
                        active_item_id: None,
                    },
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_panel::<TerminalPanel>(window, cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        (window_handle, terminal_panel)
    }

    fn serialized_pane(item: u64) -> SerializedPaneGroup {
        SerializedPaneGroup::Pane(SerializedPane {
            active: item == 1,
            children: vec![item],
            active_item: Some(item),
            pinned_count: 0,
        })
    }

    /// SOLO: after a restart, every pane of the terminal panel offers the
    /// terminal's "+" menu, not the editor's (New File, Open File...),
    /// whether a model is set up or not; with one, the inline assist
    /// button too.
    #[gpui::test]
    async fn test_restored_terminal_panes_have_terminal_buttons(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        for assistant in [Assistant::NeverSet, Assistant::Disabled, Assistant::Enabled] {
            for split in [false, true] {
                let items = if split {
                    SerializedItems::WithSplits(SerializedPaneGroup::Group {
                        axis: SerializedAxis(gpui::Axis::Horizontal),
                        flexes: None,
                        children: vec![serialized_pane(1), serialized_pane(2)],
                    })
                } else {
                    SerializedItems::NoSplits(vec![1])
                };
                let (window_handle, terminal_panel) = restore_panel(items, assistant, cx).await;
                let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
                let panes = terminal_panel.read_with(cx, |panel, _| panel.center.panes().len());
                assert_eq!(panes, if split { 2 } else { 1 }, "{assistant:?}");
                assert_terminal_menus(
                    &terminal_panel,
                    matches!(assistant, Assistant::Enabled),
                    cx,
                );
                cx.update(|window, _| window.remove_window());
                cx.run_until_parked();
            }
        }
    }

    /// SOLO: so does a pane a terminal moved to when its pane was split
    /// ("Split Right" on a pane with two terminals moves one).
    #[gpui::test]
    async fn test_moved_split_pane_has_terminal_buttons(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) =
            restore_panel(SerializedItems::NoSplits(vec![1, 2]), Assistant::NeverSet, cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 2);
        pane.update_in(cx, |pane, window, cx| {
            window.focus(&pane.focus_handle(cx), cx);
            window.dispatch_action(
                SplitRight {
                    mode: SplitMode::MovePane,
                }
                .boxed_clone(),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            terminal_panel.read_with(cx, |panel, _| panel.center.panes().len()),
            2
        );
        assert_terminal_menus(&terminal_panel, false, cx);
    }

    /// SOLO: how splitting a terminal pane is asked for.
    #[derive(Clone, Copy, Debug)]
    enum SplitTrigger {
        /// The tab bar's split button, and one of its menu's entries.
        Menu,
        /// The pane's split action, from the focused terminal.
        Action,
    }

    const MENU_DIRECTIONS: [SplitDirection; 4] = [
        SplitDirection::Right,
        SplitDirection::Left,
        SplitDirection::Up,
        SplitDirection::Down,
    ];

    /// SOLO: a panel with `count` terminals in one pane, the last active and
    /// focused, started in `cwd`.
    async fn panel_with_terminals(
        count: usize,
        cwd: Option<PathBuf>,
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<MultiWorkspace>, Entity<TerminalPanel>) {
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        for _ in 0..count {
            window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(
                            false,
                            cwd.clone(),
                            RevealStrategy::Always,
                            window,
                            cx,
                        )
                    })
                })
                .unwrap()
                .await
                .unwrap();
            cx.run_until_parked();
        }
        // Shown, as Solo shows it: what's focused when a terminal is added
        // depends on it.
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_panel::<TerminalPanel>(window, cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        (window_handle, terminal_panel)
    }

    fn pane_terminals(pane: &Entity<Pane>, cx: &VisualTestContext) -> Vec<Entity<TerminalView>> {
        pane.read_with(cx, |pane, _| {
            pane.items()
                .filter_map(|item| item.downcast::<TerminalView>())
                .collect()
        })
    }

    fn all_panel_terminals(
        terminal_panel: &Entity<TerminalPanel>,
        cx: &VisualTestContext,
    ) -> Vec<Entity<TerminalView>> {
        let panes: Vec<_> = terminal_panel.read_with(cx, |panel, _| {
            panel.center.panes().into_iter().cloned().collect()
        });
        panes
            .iter()
            .flat_map(|pane| pane_terminals(pane, cx))
            .collect()
    }

    /// SOLO: the panel's two panes, in the order they're laid out along
    /// `axis`, when it has been split once.
    fn split_layout(
        terminal_panel: &Entity<TerminalPanel>,
        cx: &VisualTestContext,
    ) -> (gpui::Axis, Entity<Pane>, Entity<Pane>) {
        terminal_panel.read_with(cx, |panel, _| match &panel.center.root {
            Member::Axis(axis) => match axis.members.as_slice() {
                [Member::Pane(first), Member::Pane(second)] => {
                    (axis.axis, first.clone(), second.clone())
                }
                _ => panic!("expected two panes side by side"),
            },
            Member::Pane(_) => panic!("the panel wasn't split"),
        })
    }

    /// SOLO: splits the panel's active pane towards `direction`, as `trigger`
    /// does it.
    fn split_terminal_pane(
        terminal_panel: &Entity<TerminalPanel>,
        direction: SplitDirection,
        trigger: SplitTrigger,
        cx: &mut VisualTestContext,
    ) {
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        pane.update_in(cx, |pane, window, cx| pane.focus_active_item(window, cx));
        cx.run_until_parked();
        match trigger {
            SplitTrigger::Menu => {
                let handle =
                    pane.read_with(cx, |pane, _| pane.split_item_context_menu_handle.clone());
                cx.update(|window, cx| handle.show(window, cx));
                cx.run_until_parked();
                let menu = handle.menu().expect("the split menu didn't open");
                // The menu takes the focus two frames after it opens (see
                // PopoverMenu), as when it's clicked. Tests have no frame
                // loop: each frame is drawn and delivered by hand.
                for _ in 0..3 {
                    cx.update(|window, cx| {
                        window.draw(cx).clear(cx);
                        window.simulate_next_frame(cx);
                    });
                    cx.run_until_parked();
                }
                let menu_focused = menu.read_with(cx, |menu, cx| menu.focus_handle(cx));
                assert!(
                    cx.update(|window, _| menu_focused.is_focused(window)),
                    "the split menu has the focus"
                );
                let index = MENU_DIRECTIONS
                    .iter()
                    .position(|menu_direction| *menu_direction == direction)
                    .unwrap();
                menu.update_in(cx, |menu, window, cx| {
                    let labels: Vec<String> = menu
                        .entry_labels()
                        .iter()
                        .map(|label| label.to_string())
                        .collect();
                    assert_eq!(labels, ["Split Right", "Split Left", "Split Up", "Split Down"]);
                    menu.select_first(&menu::SelectFirst, window, cx);
                    for _ in 0..index {
                        menu.select_next(&menu::SelectNext, window, cx);
                    }
                    menu.confirm(&menu::Confirm, window, cx);
                });
            }
            SplitTrigger::Action => {
                let action = match direction {
                    SplitDirection::Right => SplitRight::default().boxed_clone(),
                    SplitDirection::Left => SplitLeft::default().boxed_clone(),
                    SplitDirection::Up => SplitUp::default().boxed_clone(),
                    SplitDirection::Down => SplitDown::default().boxed_clone(),
                };
                cx.update(|window, cx| window.dispatch_action(action, cx));
            }
        }
        cx.run_until_parked();
    }

    /// SOLO: what a split with two terminals in the pane must leave: the
    /// active one alone in a new pane on the `direction` side, focused, the
    /// other where it was, no terminal more or less.
    fn assert_moved(
        terminal_panel: &Entity<TerminalPanel>,
        direction: SplitDirection,
        kept: &Entity<TerminalView>,
        moved: &Entity<TerminalView>,
        how: &str,
        cx: &mut VisualTestContext,
    ) {
        let context = format!("split {direction:?} {how}");
        let (axis, first, second) = split_layout(terminal_panel, cx);
        assert_eq!(axis, direction.axis(), "{context}");
        let (new_pane, old_pane) = if direction.increasing() {
            (second, first)
        } else {
            (first, second)
        };
        assert_eq!(pane_terminals(&new_pane, cx), std::slice::from_ref(moved), "{context}");
        assert_eq!(pane_terminals(&old_pane, cx), std::slice::from_ref(kept), "{context}");
        assert_eq!(all_panel_terminals(terminal_panel, cx).len(), 2, "{context}");
        let left_focused =
            cx.update(|window, cx| old_pane.focus_handle(cx).contains_focused(window, cx));
        assert!(
            !left_focused,
            "{context}: the focus went back to the pane the terminal left"
        );
        let moved_focused =
            cx.update(|window, cx| moved.focus_handle(cx).contains_focused(window, cx));
        assert!(moved_focused, "{context}: the moved terminal has the focus");
        assert_eq!(
            terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone()),
            new_pane,
            "{context}"
        );
    }

    /// SOLO: splitting a pane of two terminals moves the active one to the
    /// new pane, the same terminal, whichever direction and whether the menu
    /// or the action does it.
    #[gpui::test]
    async fn test_split_moves_active_terminal_to_new_pane(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        for (layout, trigger, direction) in [
            settings::BottomDockLayout::TerminalFirst,
            settings::BottomDockLayout::Contained,
        ]
        .into_iter()
        .flat_map(|layout| {
            [SplitTrigger::Menu, SplitTrigger::Action]
                .into_iter()
                .flat_map(move |trigger| {
                    MENU_DIRECTIONS
                        .into_iter()
                        .map(move |direction| (layout, trigger, direction))
                })
        }) {
            set_bottom_dock_layout(cx, layout);
            {
                let (window_handle, terminal_panel) = panel_with_terminals(2, None, cx).await;
                let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
                let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
                let terminals = pane_terminals(&pane, cx);
                assert_eq!(terminals.len(), 2);
                let active = pane
                    .read_with(cx, |pane, _| pane.active_item())
                    .and_then(|item| item.downcast::<TerminalView>())
                    .unwrap();
                let kept = terminals
                    .iter()
                    .find(|terminal| **terminal != active)
                    .unwrap()
                    .clone();
                let shell = active.read_with(cx, |view, _| view.terminal().clone());
                let pid = shell.read_with(cx, |terminal, _| terminal.pid());
                assert!(pid.is_some(), "the shell runs as a process");

                split_terminal_pane(&terminal_panel, direction, trigger, cx);

                let how = format!("by {trigger:?} in the {layout:?} layout");
                assert_moved(&terminal_panel, direction, &kept, &active, &how, cx);
                assert_eq!(
                    active.read_with(cx, |view, _| view.terminal().clone()),
                    shell,
                    "the same shell"
                );
                assert_eq!(
                    shell.read_with(cx, |terminal, _| terminal.pid()),
                    pid,
                    "the same process"
                );
                cx.update(|window, _| window.remove_window());
                cx.run_until_parked();
            }
        }
    }

    /// SOLO: the keys bound to splitting (ctrl-shift-5 in a terminal, ctrl-k
    /// and an arrow in a pane) do what the menu does.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    async fn test_split_keys_move_active_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        cx.update(|cx| {
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure(
                    settings::DEFAULT_KEYMAP_PATH,
                    cx,
                )
                .unwrap(),
            )
        });
        for (keys, direction) in [
            ("ctrl-shift-5", SplitDirection::Right),
            ("ctrl-k right", SplitDirection::Right),
            ("ctrl-k left", SplitDirection::Left),
            ("ctrl-k up", SplitDirection::Up),
            ("ctrl-k down", SplitDirection::Down),
        ] {
            let (window_handle, terminal_panel) = panel_with_terminals(2, None, cx).await;
            let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
            let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
            let terminals = pane_terminals(&pane, cx);
            let active = pane
                .read_with(cx, |pane, _| pane.active_item())
                .and_then(|item| item.downcast::<TerminalView>())
                .unwrap();
            let kept = terminals
                .iter()
                .find(|terminal| **terminal != active)
                .unwrap()
                .clone();
            pane.update_in(cx, |pane, window, cx| pane.focus_active_item(window, cx));
            cx.run_until_parked();

            cx.simulate_keystrokes(keys);
            cx.run_until_parked();

            assert_moved(&terminal_panel, direction, &kept, &active, keys, cx);
            cx.update(|window, _| window.remove_window());
            cx.run_until_parked();
        }
    }

    /// SOLO: what the terminal reports as its directory, once it does.
    fn reported_directory(
        terminal: &Entity<Terminal>,
        cx: &mut VisualTestContext,
    ) -> Option<PathBuf> {
        for _ in 0..200 {
            if let Some(directory) =
                terminal.read_with(cx, |terminal, _| terminal.working_directory())
            {
                return Some(directory);
            }
            // Real time: the shell runs on its own.
            std::thread::sleep(Duration::from_millis(50));
            cx.run_until_parked();
        }
        None
    }

    /// SOLO: a pane with one terminal keeps it, on the side split towards,
    /// and gets a new one, in its directory, on the other side.
    #[gpui::test]
    async fn test_split_of_lone_terminal_opens_one_beside_it(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let directory = tempfile::tempdir().unwrap();
        let directory_path = std::fs::canonicalize(directory.path()).unwrap();
        for trigger in [SplitTrigger::Menu, SplitTrigger::Action] {
            for direction in MENU_DIRECTIONS {
                let context = format!("split {direction:?} by {trigger:?}");
                let (window_handle, terminal_panel) =
                    panel_with_terminals(1, Some(directory.path().to_path_buf()), cx).await;
                let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
                let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
                let [original] = pane_terminals(&pane, cx).try_into().unwrap();
                // Where the shell says it is, as Solo's shell integration does.
                let uri = format!(
                    "\x1b]7;file:///{}\x07",
                    directory.path().to_string_lossy().replace('\\', "/")
                );
                original.update(cx, |view, cx| {
                    view.terminal()
                        .update(cx, |terminal, cx| terminal.write_raw_output(uri.as_bytes(), cx))
                });
                let original_terminal = original.read_with(cx, |view, _| view.terminal().clone());
                assert!(reported_directory(&original_terminal, cx).is_some());

                split_terminal_pane(&terminal_panel, direction, trigger, cx);

                let (axis, first, second) = split_layout(&terminal_panel, cx);
                assert_eq!(axis, direction.axis(), "{context}");
                let (original_pane, other_pane) = if direction.increasing() {
                    (second, first)
                } else {
                    (first, second)
                };
                assert_eq!(original_pane, pane, "{context}: the pane stays");
                assert_eq!(
                    pane_terminals(&original_pane, cx),
                    std::slice::from_ref(&original),
                    "{context}"
                );
                let [new_terminal] = pane_terminals(&other_pane, cx).try_into().unwrap();
                assert_ne!(new_terminal, original, "{context}");
                assert_eq!(all_panel_terminals(&terminal_panel, cx).len(), 2, "{context}");
                let original_focused = cx.update(|window, cx| {
                    original.focus_handle(cx).contains_focused(window, cx)
                });
                assert!(original_focused, "{context}: the terminal keeps the focus");

                let new_terminal = new_terminal.read_with(cx, |view, _| view.terminal().clone());
                let new_directory = reported_directory(&new_terminal, cx)
                    .and_then(|directory| std::fs::canonicalize(directory).ok());
                assert_eq!(new_directory, Some(directory_path.clone()), "{context}");
                let terminal_id = |terminal: &Entity<Terminal>, cx: &VisualTestContext| {
                    terminal.read_with(cx, |terminal, _| {
                        terminal
                            .shell_integration()
                            .terminal_id()
                            .map(str::to_string)
                    })
                };
                let original_id = terminal_id(&original_terminal, cx);
                let new_id = terminal_id(&new_terminal, cx);
                assert!(original_id.is_some(), "{context}: the terminal has an id");
                assert!(new_id.is_some(), "{context}: the new terminal has an id");
                assert_ne!(
                    new_id, original_id,
                    "{context}: a terminal of its own, not a clone sharing the id"
                );
                cx.update(|window, _| window.remove_window());
                cx.run_until_parked();
            }
        }
    }

    /// SOLO: in a remote project, splitting a pane whose only terminal runs
    /// on this computer (a local terminal) opens another local terminal, not
    /// a shell on the remote host given a path of this computer.
    #[gpui::test]
    async fn test_split_of_lone_local_terminal_in_remote_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);
        let (project, _workspace, window_handle) =
            crate::tests::init_remote_test_with_window(cx, server_cx).await;
        assert!(project.read_with(cx, |project, _| project.is_via_remote_server()));
        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .unwrap();
        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(true, None, RevealStrategy::Always, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_panel::<TerminalPanel>(window, cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        let [original] = pane_terminals(&pane, cx).try_into().unwrap();
        let original_terminal = original.read_with(cx, |view, _| view.terminal().clone());
        // Where the shell says it is, as Solo's shell integration does.
        let directory = tempfile::tempdir().unwrap();
        let uri = format!(
            "\x1b]7;file:///{}\x07",
            directory.path().to_string_lossy().replace('\\', "/")
        );
        original_terminal.update(cx, |terminal, cx| {
            terminal.write_raw_output(uri.as_bytes(), cx)
        });
        assert!(
            reported_directory(&original_terminal, cx).is_some(),
            "a local terminal reports its directory"
        );

        split_terminal_pane(&terminal_panel, SplitDirection::Right, SplitTrigger::Menu, cx);

        let (_, left, right) = split_layout(&terminal_panel, cx);
        assert_eq!(pane_terminals(&right, cx), std::slice::from_ref(&original));
        let [new_terminal] = pane_terminals(&left, cx).try_into().unwrap();
        let new_terminal = new_terminal.read_with(cx, |view, _| view.terminal().clone());
        // A terminal on the remote host reports none.
        assert!(
            reported_directory(&new_terminal, cx).is_some(),
            "the new terminal runs on this computer"
        );
    }

    /// SOLO: an agent's terminal moves with what it runs: the same terminal,
    /// its status, its pin, the pane's zoom. (That its process goes on is
    /// tested with a shell in `test_split_moves_active_terminal_to_new_pane`.)
    #[gpui::test]
    async fn test_split_keeps_agent_running_in_moved_terminal(cx: &mut TestAppContext) {
        use crate::agent_status::AgentStatus;

        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = panel_with_terminals(1, None, cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        // The agent's terminal shows what the test writes, not a shell whose
        // prompt would tell its status apart.
        let agent = pane.update_in(cx, |pane, window, cx| {
            let workspace = terminal_panel.read(cx).workspace.clone();
            let project = workspace
                .read_with(cx, |workspace, _| workspace.project().downgrade())
                .unwrap();
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    terminal::terminal_settings::CursorShape::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    util::paths::PathStyle::local(),
                )
                .subscribe(cx)
            });
            let agent =
                cx.new(|cx| TerminalView::new(terminal, workspace, None, project, window, cx));
            pane.add_item(Box::new(agent.clone()), true, true, None, window, cx);
            agent
        });
        cx.run_until_parked();
        // An agent at work, as its shell and its screen show it.
        let write = |bytes: &[u8], cx: &mut VisualTestContext| {
            agent.update(cx, |view, cx| {
                view.terminal()
                    .update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx))
            });
            cx.run_until_parked();
        };
        write(b"\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        // Output right after input or a resize is the program answering it.
        std::thread::sleep(Duration::from_millis(500));
        write(b"aider\r\n\x1b]633;E;aider\x07\x1b]133;C\x07spinner", cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.focus_active_item(window, cx);
            window.dispatch_action(workspace::TogglePinTab.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |pane, _| pane.pinned_count()), 1);
        pane.update(cx, |pane, cx| pane.set_zoomed(true, cx));
        let terminal = agent.read_with(cx, |view, _| view.terminal().clone());
        let status = |cx: &mut VisualTestContext| {
            agent.read_with(cx, |view, _| {
                view.agent_status()
                    .map(|(name, status)| (name.to_string(), status))
            })
        };
        assert_eq!(
            status(cx),
            Some(("aider".to_string(), AgentStatus::Working)),
            "before the split"
        );
        split_terminal_pane(&terminal_panel, SplitDirection::Right, SplitTrigger::Menu, cx);

        let (_, left, right) = split_layout(&terminal_panel, cx);
        assert_eq!(pane_terminals(&right, cx), std::slice::from_ref(&agent));
        assert_eq!(left, pane);
        assert_eq!(
            agent.read_with(cx, |view, _| view.terminal().clone()),
            terminal,
            "the same terminal"
        );
        assert_eq!(
            status(cx),
            Some(("aider".to_string(), AgentStatus::Working)),
            "after the split"
        );
        assert_eq!(right.read_with(cx, |pane, _| pane.pinned_count()), 1, "pinned");
        assert_eq!(left.read_with(cx, |pane, _| pane.pinned_count()), 0);
        assert!(right.read_with(cx, |pane, _| pane.is_zoomed()), "zoomed");
    }

    /// SOLO: the split is saved as the panel lays it out, and comes back so
    /// after a restart.
    #[gpui::test]
    async fn test_split_terminal_layout_is_restored(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = panel_with_terminals(2, None, cx).await;
        let serialized = {
            let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
            let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
            let moved = pane
                .read_with(cx, |pane, _| pane.active_item())
                .and_then(|item| item.downcast::<TerminalView>())
                .unwrap();
            let kept = pane_terminals(&pane, cx)
                .into_iter()
                .find(|terminal| *terminal != moved)
                .unwrap();
            split_terminal_pane(&terminal_panel, SplitDirection::Right, SplitTrigger::Action, cx);
            let serialized = terminal_panel.update(cx, |panel, cx| {
                serialize_pane_group(&panel.center, &panel.active_pane, cx)
            });
            let SerializedPaneGroup::Group { axis, children, .. } = &serialized else {
                panic!("not saved as split: {serialized:?}");
            };
            assert_eq!(axis.0, gpui::Axis::Horizontal);
            let item_ids: Vec<_> = children
                .iter()
                .map(|child| match child {
                    SerializedPaneGroup::Pane(pane) => (pane.children.clone(), pane.active),
                    SerializedPaneGroup::Group { .. } => panic!("nested group"),
                })
                .collect();
            assert_eq!(
                item_ids,
                [
                    (vec![kept.entity_id().as_u64()], false),
                    (vec![moved.entity_id().as_u64()], true),
                ]
            );
            cx.update(|window, _| window.remove_window());
            cx.run_until_parked();
            serialized
        };

        let (window_handle, terminal_panel) = restore_panel(
            SerializedItems::WithSplits(serialized),
            Assistant::NeverSet,
            cx,
        )
        .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let (axis, left, right) = split_layout(&terminal_panel, cx);
        assert_eq!(axis, gpui::Axis::Horizontal);
        assert_eq!(pane_terminals(&left, cx).len(), 1);
        assert_eq!(pane_terminals(&right, cx).len(), 1);
        assert_eq!(
            terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone()),
            right
        );
        assert_terminal_menus(&terminal_panel, false, cx);
    }

    #[gpui::test]
    async fn test_local_terminal_in_local_project(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let result = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        true,
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_ok(),
            "local terminal should successfully create in local project"
        );
    }

    struct FocusOnlyModal {
        focus_handle: gpui::FocusHandle,
    }
    impl gpui::EventEmitter<gpui::DismissEvent> for FocusOnlyModal {}
    impl gpui::Focusable for FocusOnlyModal {
        fn focus_handle(&self, _: &gpui::App) -> gpui::FocusHandle {
            self.focus_handle.clone()
        }
    }
    impl Render for FocusOnlyModal {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::div().track_focus(&self.focus_handle)
        }
    }
    impl workspace::ModalView for FocusOnlyModal {}

    async fn open_center_display_terminal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) {
        workspace
            .update_in(cx, |workspace, window, cx| {
                TerminalPanel::add_center_terminal(workspace, window, cx, |_, cx| {
                    let terminal = cx.new(|cx| {
                        terminal::TerminalBuilder::new_display_only(
                            terminal::terminal_settings::CursorShape::default(),
                            terminal::terminal_settings::AlternateScroll::On,
                            None,
                            0,
                            cx.background_executor(),
                            util::paths::PathStyle::local(),
                        )
                        .subscribe(cx)
                    });
                    gpui::Task::ready(Ok(terminal))
                })
            })
            .await
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_center_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.has_active_modal(window, cx));
            assert!(
                modal_focus_handle.is_focused(window),
                "the modal should hold focus before the terminal is created"
            );
        });

        open_center_display_terminal(&workspace, cx).await;

        workspace.update_in(cx, |_, window, _| {
            assert!(
                modal_focus_handle.is_focused(window),
                "a background center terminal must not steal focus from an active modal"
            );
        });
    }

    #[gpui::test]
    async fn test_center_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        open_center_display_terminal(&workspace, cx).await;

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.has_active_modal(window, cx));
            let terminal_view = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new center terminal should be the active item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new center terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "a panel terminal that finishes spawning must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "a panel terminal that finishes spawning must not steal focus from an active modal"
            );
        });
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.active_pane.read(cx).items_len(),
                1,
                "the terminal should still be added to the panel"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        cx.run_until_parked();

        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            let terminal_view = terminal_panel
                .active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new terminal should be the active panel item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new panel terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_task_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a task terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "a task terminal that finishes spawning must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "a task terminal that finishes spawning must not steal focus from an active modal"
            );
        });
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.active_pane.read(cx).items_len(),
                1,
                "the task terminal should still be added to the panel"
            );
        });
    }

    #[gpui::test]
    async fn test_task_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a task terminal");
        cx.run_until_parked();

        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            let terminal_view = terminal_panel
                .active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new task terminal should be the active panel item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new task terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_finished_restoration_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_panel::<TerminalPanel>(window, cx);
        });
        cx.run_until_parked();

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.active_item(cx).is_none()
                    && workspace
                        .is_dock_at_position_open(terminal_panel.read(cx).position(window, cx), cx),
                "the restoration focus conditions should hold, otherwise this test is vacuous"
            );
        });

        window_handle
            .update(cx, |_, window, cx| {
                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                window.spawn(cx, async move |cx| {
                    TerminalPanel::restore_serialized_state(workspace, terminal_panel, cx).await
                })
            })
            .expect("Failed to restore serialized state")
            .await
            .expect("Failed to restore serialized state");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "finishing restoration must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "finishing restoration must not steal focus from an active modal"
            );
        });
    }

    #[gpui::test]
    async fn test_inline_assist_tooltip_shows_keybinding_of_active_terminal(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-enter",
                InlineAssist::default(),
                Some("Terminal"),
            )])
        });

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel.update(cx, |panel, cx| panel.set_assistant_enabled(true, cx));
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let button_bounds = cx
            .debug_bounds("ICON-ZedAssistant")
            .expect("inline assist button should be rendered in the terminal tab bar");
        cx.simulate_mouse_move(button_bounds.center(), None, Modifiers::default());

        cx.executor().advance_clock(Duration::from_millis(600));
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("KEY_BINDING-enter").is_some(),
            "tooltip should show the InlineAssist keybinding resolved in the terminal's context"
        );
    }

    // On Windows `echo` is a shell builtin rather than an executable, so spawning it directly fails.
    fn echo_task() -> SpawnInTerminal {
        let (command, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/C".to_owned(), "echo".to_owned()])
        } else {
            ("echo", Vec::new())
        };
        SpawnInTerminal {
            command: Some(command.to_owned()),
            args,
            ..SpawnInTerminal::default()
        }
    }

    async fn init_workspace_with_panel(
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<MultiWorkspace>, Entity<TerminalPanel>) {
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .expect("Failed to initialize workspace with terminal panel");

        (window_handle, terminal_panel)
    }

    #[gpui::test]
    async fn test_panel_terminals_emit_workspace_item_events(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("Failed to read workspace");

        let added_items = Rc::new(RefCell::new(Vec::new()));
        let removed_items = Rc::new(RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let added_items = added_items.clone();
            let removed_items = removed_items.clone();
            cx.subscribe(
                &workspace,
                move |_, event: &workspace::Event, _| match event {
                    workspace::Event::ItemAdded { item } => {
                        added_items.borrow_mut().push(item.item_id())
                    }
                    workspace::Event::ItemRemoved { item_id } => {
                        removed_items.borrow_mut().push(*item_id)
                    }
                    _ => {}
                },
            )
        });

        for _ in 0..2 {
            window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                    })
                })
                .expect("Failed to update workspace")
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();

        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        let item_ids = pane.read_with(cx, |pane, _| {
            pane.items().map(|item| item.item_id()).collect::<Vec<_>>()
        });
        assert_eq!(item_ids.len(), 2);
        assert_eq!(*added_items.borrow(), item_ids);

        window_handle
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(item_ids[0], SaveIntent::Skip, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to close panel terminal");
        cx.run_until_parked();

        assert_eq!(*removed_items.borrow(), vec![item_ids[0]]);
    }

    #[gpui::test]
    async fn test_terminal_panel_starts_open_follows_setting(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        !terminal_panel.starts_open(window, cx),
                        "terminal panel should not start open when disabled"
                    );
                });
            })
            .expect("Failed to read terminal panel starts_open default");

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().starts_open = Some(true);
            });
        });

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        terminal_panel.starts_open(window, cx),
                        "terminal panel should start open when configured"
                    );
                });
            })
            .expect("Failed to read configured terminal panel starts_open");
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_by_default(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");

        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "Terminal should be added to the panel when no center terminal is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_center_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        assert_eq!(center_items_before, 1, "Center pane should have 1 terminal");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let active_item = workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .expect("Center pane should have an active item");
                    let terminal_view = active_item
                        .downcast::<TerminalView>()
                        .expect("Active center item should be a TerminalView");
                    window.focus(&terminal_view.focus_handle(cx), cx);
                })
            })
            .expect("Failed to focus terminal view");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        assert_eq!(
            center_items_after,
            center_items_before + 1,
            "New terminal should be added to the center pane"
        );
        assert_eq!(
            panel_items_after, panel_items_before,
            "Terminal panel should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_when_panel_focused(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                window.focus(&terminal_panel.read(cx).focus_handle(cx), cx);
            })
            .expect("Failed to focus terminal panel");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "New terminal should be added to the panel when panel is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_local_terminal_opens_in_center_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let active_item = workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .expect("Center pane should have an active item");
                    let terminal_view = active_item
                        .downcast::<TerminalView>()
                        .expect("Active center item should be a TerminalView");
                    window.focus(&terminal_view.focus_handle(cx), cx);
                })
            })
            .expect("Failed to focus terminal view");
        cx.run_until_parked();

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal { local: true },
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal with local=true");
        cx.run_until_parked();

        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        assert_eq!(
            center_items_after,
            center_items_before + 1,
            "New local terminal should be added to the center pane"
        );
        assert_eq!(
            panel_items_after, panel_items_before,
            "Terminal panel should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_when_panel_focused_and_center_has_terminal(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                window.focus(&terminal_panel.read(cx).focus_handle(cx), cx);
            })
            .expect("Failed to focus terminal panel");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "New terminal should go to panel when panel is focused, even if center has a terminal"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal when panel is focused"
        );
    }

    fn set_bottom_dock_layout(cx: &mut TestAppContext, layout: settings::BottomDockLayout) {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.bottom_dock_layout = Some(layout);
            });
        });
    }

    fn bind_terminal_keys(cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("ctrl-`", Toggle, Some("Workspace")),
                gpui::KeyBinding::new(
                    "ctrl-shift-`",
                    workspace::NewTerminal::default(),
                    Some("Workspace"),
                ),
            ])
        });
    }

    fn panel_terminal_count(
        terminal_panel: &Entity<TerminalPanel>,
        cx: &VisualTestContext,
    ) -> usize {
        terminal_panel.read_with(cx, |panel, cx| {
            panel
                .center
                .panes()
                .iter()
                .map(|pane| pane.read(cx).items_len())
                .sum()
        })
    }

    fn terminal_dock_open(
        window_handle: gpui::WindowHandle<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> bool {
        window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .bottom_dock()
                    .read(cx)
                    .is_open()
            })
            .unwrap()
    }

    /// Closes the panel's active terminal, as its tab's close button would.
    async fn close_panel_terminal(
        terminal_panel: &Entity<TerminalPanel>,
        cx: &mut VisualTestContext,
    ) {
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        let item_id = pane.read_with(cx, |pane, _| pane.active_item().unwrap().item_id());
        pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item_id, workspace::SaveIntent::Skip, window, cx)
        })
        .await
        .unwrap();
        cx.run_until_parked();
        assert_eq!(panel_terminal_count(terminal_panel, cx), 0);
    }

    /// Opens a terminal in the panel and then closes it.
    async fn open_and_close_panel_terminal(
        terminal_panel: &Entity<TerminalPanel>,
        cx: &mut VisualTestContext,
    ) {
        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            terminal_panel.new_terminal_from_empty_state(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(panel_terminal_count(terminal_panel, cx), 1);
        close_panel_terminal(terminal_panel, cx).await;
    }

    // SOLO: the terminal-first layout keeps its terminal column open with
    // an empty state once the last terminal closes.
    #[gpui::test]
    async fn test_terminal_first_layout_keeps_column_when_last_terminal_closes(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);
        set_bottom_dock_layout(cx, settings::BottomDockLayout::TerminalFirst);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        bind_terminal_keys(cx);

        open_and_close_panel_terminal(&terminal_panel, cx).await;
        assert!(
            terminal_dock_open(window_handle, cx),
            "the terminal column should stay open"
        );
        terminal_panel.update_in(cx, |panel, window, cx| {
            assert!(panel.shows_empty_state(window, cx));
            cx.notify();
        });
        // A fake: tests never look up or run real agents.
        set_installed(&["claude"], true, cx);
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("terminal-empty-state").is_some(),
            "the empty state should be drawn"
        );

        // Its "New Terminal" button.
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal_from_empty_state(window, cx)
        });
        cx.run_until_parked();
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);
        terminal_panel.update_in(cx, |panel, window, cx| {
            assert!(!panel.shows_empty_state(window, cx));
        });
        assert!(cx.debug_bounds("terminal-empty-state").is_none());

        // Ctrl+Shift+` from the empty state.
        close_panel_terminal(&terminal_panel, cx).await;
        assert!(terminal_dock_open(window_handle, cx));
        cx.simulate_keystrokes("ctrl-shift-`");
        cx.run_until_parked();
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);

        // Ctrl+` from the empty state hides the column; once more brings it
        // back with a new terminal.
        close_panel_terminal(&terminal_panel, cx).await;
        cx.simulate_keystrokes("ctrl-`");
        cx.run_until_parked();
        assert!(!terminal_dock_open(window_handle, cx));
        cx.simulate_keystrokes("ctrl-`");
        cx.run_until_parked();
        assert!(terminal_dock_open(window_handle, cx));
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);
    }

    // SOLO: the empty state lists the installed agents in the catalog's
    // order, at most four, then "Install Agents…"; with none installed it
    // says so in the buttons' place.
    #[gpui::test]
    async fn test_empty_state_lists_installed_agents(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        set_bottom_dock_layout(cx, settings::BottomDockLayout::TerminalFirst);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        open_and_close_panel_terminal(&terminal_panel, cx).await;

        // As on a machine with nothing installed.
        set_installed(&[], false, cx);
        assert!(cx.debug_bounds("terminal-empty-no-agents").is_some());
        assert!(cx.debug_bounds("terminal-empty-install-agents").is_some());
        assert!(cx.debug_bounds("agent-logo-AiClaude").is_none());

        // Only Claude Code, as on the acceptance machine.
        set_installed(&["claude"], true, cx);
        assert!(cx.debug_bounds("terminal-empty-no-agents").is_none());
        assert!(cx.debug_bounds("agent-logo-AiClaude").is_some());
        assert!(cx.debug_bounds("agent-logo-AiGemini").is_none());
        assert!(cx.debug_bounds("terminal-empty-install-agents").is_some());

        // Six of the common agents are installed: the first four show.
        set_installed(
            &["opencode", "copilot", "gemini", "codex", "claude", "qwen"],
            true,
            cx,
        );
        for shown in [
            "agent-logo-AiClaude",
            "agent-logo-AiOpenAi",
            "agent-logo-AiGemini",
            "agent-logo-Copilot",
        ] {
            assert!(cx.debug_bounds(shown).is_some(), "{shown}");
        }
        assert!(cx.debug_bounds("agent-logo-AiOpenCode").is_none());
        assert!(cx.debug_bounds("agent-initial").is_none());

        // "Install Agents…" opens the window.
        let button = cx
            .debug_bounds("terminal-empty-install-agents")
            .expect("the install button");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let workspace = terminal_panel
            .read_with(cx, |panel, _| panel.workspace.upgrade())
            .unwrap();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<crate::agent_install::InstallAgentsModal>(cx)
                .is_some()
        }));
    }

    // SOLO: the "+" menu offers the installed agents and "Install Agents…",
    // and in Chinese has no English: run with `SOLO_LANGUAGE=zh` to check it.
    #[gpui::test]
    async fn test_plus_menu_lists_installed_agents(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal_from_empty_state(window, cx)
        });
        cx.run_until_parked();

        set_installed(&["codex", "claude", "gemini", "kimi"], true, cx);
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());

        assert_terminal_menus(&terminal_panel, false, cx);
        let labels = new_menu_labels(&pane, cx);
        assert_eq!(
            &labels[..5],
            [
                "New Terminal",
                "Claude Code",
                "Codex",
                "Gemini CLI",
                "Kimi Code CLI"
            ]
        );
        // Only when the interface is Chinese (`SOLO_LANGUAGE=zh`): the test
        // doesn't change the global language, which other tests read.
        if util::i18n::is_chinese() {
            let agents = ["Claude Code", "Codex", "Gemini CLI", "Kimi Code CLI"];
            for label in &labels {
                assert!(
                    agents.contains(&label.as_str())
                        || !label.is_ascii()
                        || util::i18n::chinese(label).is_some(),
                    "{label:?} has no Chinese"
                );
            }
            assert!(labels.iter().any(|label| label == "安装 agent…"), "{labels:?}");
        }

        set_installed(&[], false, cx);
        assert_terminal_menus(&terminal_panel, false, cx);
    }

    // SOLO: "Install" opens a terminal titled for the agent with its install
    // command in the input, not run; once a command that was started there
    // finishes, the agents are looked for again with the registry's `PATH`.
    #[gpui::test]
    async fn test_install_fills_the_command_without_running_it(cx: &mut TestAppContext) {
        use crate::agent_install::{
            AgentInventory, CATALOG, InstalledAgent, Scan, install_in_new_terminal,
        };
        fn after_install(_: bool) -> Scan {
            Scan {
                installed: vec![InstalledAgent {
                    spec: &CATALOG[2],
                    version: Some("0.9.1".into()),
                }],
                npm_found: true,
            }
        }

        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        set_installed(&[], true, cx);
        cx.update(|_, cx| {
            AgentInventory::global(cx)
                .update(cx, |inventory, _| inventory.set_scanner(after_install))
        });
        let workspace = terminal_panel
            .read_with(cx, |panel, _| panel.workspace.upgrade())
            .unwrap();

        cx.update(|window, cx| install_in_new_terminal(&workspace, &CATALOG[2], window, cx));
        cx.run_until_parked();
        let views = cx.update(|_, cx| crate::command_blocks::terminal_views(&workspace, cx));
        assert_eq!(views.len(), 1);
        let view = &views[0];
        let terminal = view.read_with(cx, |view, _| view.terminal().clone());
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.custom_title(),
                Some(util::i18n::tr("Install Gemini CLI", "安装 Gemini CLI"))
            );
            assert_eq!(
                view.pending_workflow.as_deref(),
                Some("npm install -g @google/gemini-cli"),
                "the command is in the input"
            );
            assert!(
                view.pending_install_hint.is_some() && view.install_hint.is_none(),
                "the hint waits for the command to be in the input"
            );
            let terminal = view.terminal().read(cx);
            assert!(!terminal.keyboard_input_sent());
            assert!(
                terminal.shell_integration().blocks().is_empty(),
                "nothing ran"
            );
        });

        // The shell's own commands don't count; the ones the user starts do.
        terminal.update(cx, |_, cx| cx.emit(terminal::Event::CommandFinished));
        cx.run_until_parked();
        let installed = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| AgentInventory::global(cx).read(cx).installed().len())
        };
        assert_eq!(installed(cx), 0);
        terminal.update(cx, |_, cx| cx.emit(terminal::Event::CommandStarted));
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.install_hint.is_none()));
        assert_eq!(installed(cx), 0);
        terminal.update(cx, |_, cx| cx.emit(terminal::Event::CommandFinished));
        cx.run_until_parked();
        assert_eq!(installed(cx), 1);
    }

    // SOLO: with no input to fill (turned off, or a shell without Solo's
    // integration), the install command is typed into the shell, still
    // without Enter, and no "Press Enter to run" shows.
    #[gpui::test]
    async fn test_install_command_is_typed_when_the_input_never_shows(cx: &mut TestAppContext) {
        use crate::agent_install::{CATALOG, install_in_new_terminal};
        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let workspace = terminal_panel
            .read_with(cx, |panel, _| panel.workspace.upgrade())
            .unwrap();
        cx.update(|window, cx| install_in_new_terminal(&workspace, &CATALOG[2], window, cx));
        cx.run_until_parked();
        let views = cx.update(|_, cx| crate::command_blocks::terminal_views(&workspace, cx));
        let view = &views[0];
        view.read_with(cx, |view, _| assert!(view.pending_workflow.is_some()));

        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.pending_workflow.is_none() && view.pending_install_hint.is_none());
            assert!(view.install_hint.is_none());
            assert!(!view.terminal().read(cx).keyboard_input_sent());
            assert!(
                view.terminal()
                    .read(cx)
                    .shell_integration()
                    .blocks()
                    .is_empty(),
                "nothing ran"
            );
        });
    }


    // SOLO: the window's "Install" for an agent, and "Node.js Website" for
    // one that needs npm when npm isn't there.
    #[gpui::test]
    async fn test_install_window_buttons(cx: &mut TestAppContext) {
        use crate::agent_install::InstallAgentsModal;
        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let workspace = terminal_panel
            .read_with(cx, |panel, _| panel.workspace.upgrade())
            .unwrap();
        let modal_open = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<InstallAgentsModal>(cx).is_some()
            })
        };

        // From the command palette's action; no npm.
        set_installed(&["claude"], false, cx);
        cx.dispatch_action(crate::agent_install::InstallAgents);
        cx.run_until_parked();
        assert!(modal_open(cx));
        let node = cx
            .debug_bounds("install-agents-action-gemini")
            .expect("Gemini CLI's row");
        cx.simulate_click(node.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://nodejs.org/en/download")
        );
        assert!(modal_open(cx), "the window stays");
        assert_eq!(
            cx.update(|_, cx| crate::command_blocks::terminal_views(&workspace, cx).len()),
            0,
            "nothing was installed"
        );

        // npm is there: "Install" opens the terminal and closes the window.
        set_installed(&["claude"], true, cx);
        let install = cx
            .debug_bounds("install-agents-action-gemini")
            .expect("Gemini CLI's row");
        cx.simulate_click(install.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(!modal_open(cx));
        let views = cx.update(|_, cx| crate::command_blocks::terminal_views(&workspace, cx));
        assert_eq!(views.len(), 1);
        views[0].read_with(cx, |view, _| {
            assert_eq!(
                view.pending_workflow.as_deref(),
                Some("npm install -g @google/gemini-cli")
            );
        });
    }

    // SOLO: the terminal-first layout hides its terminal column from the
    // tab bar, not from the status bar; its terminals keep running.
    #[gpui::test]
    async fn test_terminal_first_layout_hides_column_from_tab_bar(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        set_bottom_dock_layout(cx, settings::BottomDockLayout::TerminalFirst);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal_from_empty_state(window, cx)
        });
        cx.run_until_parked();
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);
        let focus_terminal_pane = |cx: &mut VisualTestContext| {
            let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
            pane.update_in(cx, |pane, window, cx| {
                window.focus(&pane.focus_handle(cx), cx)
            });
            cx.run_until_parked();
        };
        focus_terminal_pane(cx);
        assert!(terminal_dock_open(window_handle, cx));
        assert!(
            cx.debug_bounds("ICON-TerminalAlt").is_none(),
            "no terminal button in the status bar"
        );

        let hide = cx
            .debug_bounds("ICON-HideTerminalColumn")
            .expect("the tab bar's hide button");
        cx.simulate_click(hide.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(!terminal_dock_open(window_handle, cx));
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);
        assert!(cx.debug_bounds("ICON-TerminalAlt").is_none());

        // Other layouts keep Zed's status bar button and no hide button.
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.bottom_dock_layout =
                        Some(settings::BottomDockLayout::Contained);
                });
            })
        });
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.toggle_dock(DockPosition::Bottom, window, cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        focus_terminal_pane(cx);
        assert!(terminal_dock_open(window_handle, cx));
        assert!(cx.debug_bounds("ICON-TerminalAlt").is_some());
        assert!(cx.debug_bounds("ICON-HideTerminalColumn").is_none());
    }

    // SOLO: the "+" menu: New Terminal, New Terminal in New Worktree…
    // (the new-worktree dialog), then Run Workflow… (the workflow list, whose
    // workflow fills a new terminal's input).
    #[gpui::test]
    async fn test_new_menu_opens_worktree_dialog_and_workflows(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        // The menu's entries, as it dispatches them from the terminal pane.
        // (Keys sent in a test don't reach the popover menu itself.)
        let choose = |action: Box<dyn gpui::Action>, cx: &mut VisualTestContext| {
            pane.update_in(cx, |pane, window, cx| {
                window.focus(&pane.focus_handle(cx), cx)
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.dispatch_action(action, cx));
            cx.run_until_parked();
        };

        choose(solo_actions::agent_task::NewAgentTask.boxed_clone(), cx);
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace
                    .active_modal::<crate::agent_tasks::NewAgentTaskModal>(cx)
                    .is_some(),
                "New Terminal in New Worktree… should open its dialog"
            );
            workspace.hide_modal(window, cx);
        });

        choose(crate::run_workflow::RunWorkflow.boxed_clone(), cx);
        let picker = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<crate::run_workflow::RunWorkflowModal>(cx)
                .expect("Run Workflow… should open the list")
                .read(cx)
                .picker()
                .clone()
        });

        // A workflow goes into a new terminal's input, not run.
        let before = panel_terminal_count(&terminal_panel, cx);
        picker.update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .select_named("Create a git branch and switch to it");
            picker.delegate.confirm(false, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(panel_terminal_count(&terminal_panel, cx), before + 1);
        let view = terminal_panel.read_with(cx, |panel, cx| {
            panel
                .active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .unwrap()
        });
        let filled = view.read_with(cx, |view, cx| {
            view.pending_workflow
                .clone()
                .or_else(|| view.input.as_ref().map(|input| input.read(cx).text(cx)))
        });
        assert_eq!(filled.as_deref(), Some("git switch -c {{branch}}"));
    }

    // SOLO: other layouts keep Zed's behavior: the dock closes with its
    // last terminal, and Ctrl+` / Ctrl+Shift+` bring a terminal back.
    #[gpui::test]
    async fn test_other_layouts_close_dock_with_last_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        set_bottom_dock_layout(cx, settings::BottomDockLayout::Contained);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        bind_terminal_keys(cx);

        open_and_close_panel_terminal(&terminal_panel, cx).await;
        assert!(
            !terminal_dock_open(window_handle, cx),
            "the dock should close with its last terminal"
        );
        assert!(cx.debug_bounds("terminal-empty-state").is_none());

        cx.simulate_keystrokes("ctrl-`");
        cx.run_until_parked();
        assert!(terminal_dock_open(window_handle, cx));
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);

        close_panel_terminal(&terminal_panel, cx).await;
        assert!(!terminal_dock_open(window_handle, cx));
        cx.simulate_keystrokes("ctrl-shift-`");
        cx.run_until_parked();
        assert!(terminal_dock_open(window_handle, cx));
        assert_eq!(panel_terminal_count(&terminal_panel, cx), 1);
    }

    fn set_max_tabs(cx: &mut TestAppContext, value: Option<usize>) {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.max_tabs = value.map(|v| NonZero::new(v).unwrap())
            });
        });
    }

    /// SOLO: writes the terminal-first layout to the settings file, which
    /// the swap rewrites (and the settings with it).
    fn seed_terminal_first_settings_file(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Arc<dyn Fs> {
        let fs = workspace.read_with(cx, |workspace, cx| {
            workspace.project().read(cx).fs().clone()
        });
        cx.update(|_, cx| {
            settings::update_settings_file(fs.clone(), cx, |settings, _| {
                settings.workspace.bottom_dock_layout =
                    Some(settings::BottomDockLayout::TerminalFirst);
                let terminal = settings.terminal.get_or_insert_default();
                terminal.starts_open = Some(false);
                // The input box takes the focus from the terminal once the
                // shell shows its prompt, whenever that is.
                terminal.input_editor = Some(false);
            })
        });
        cx.run_until_parked();
        fs
    }

    /// SOLO: draws the window again, as a change to the settings file does,
    /// and returns where `selector` was drawn.
    fn drawn(selector: &'static str, cx: &mut VisualTestContext) -> Option<gpui::Bounds<Pixels>> {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.debug_bounds(selector)
    }

    // SOLO: "Swap Terminal and Editor", between zoom and hide in the focused
    // terminal pane's tab bar while the terminal column and the editor are
    // both shown. It swaps them and back; the terminal keeps its size and the
    // focus, and the hide button points the way the column goes.
    #[gpui::test]
    async fn test_swap_terminal_and_editor_button(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        set_bottom_dock_layout(cx, settings::BottomDockLayout::TerminalFirst);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let fs = seed_terminal_first_settings_file(&workspace, cx);
        cx.update(|_, cx| assert!(!TerminalSettings::get_global(cx).input_editor));
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal_from_empty_state(window, cx)
        });
        cx.run_until_parked();
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        let terminal_view = pane.read_with(cx, |pane, _| {
            pane.active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("a terminal")
        });
        let focus_terminal = |cx: &mut VisualTestContext| {
            terminal_view.update_in(cx, |view, window, cx| {
                window.focus(&view.focus_handle(cx), cx)
            });
            cx.run_until_parked();
        };
        let terminal_focused = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| terminal_view.focus_handle(cx).is_focused(window))
        };

        // No file open: the terminal takes the width; nothing to swap.
        focus_terminal(cx);
        assert!(drawn("ICON-HideTerminalColumn", cx).is_some());
        assert!(drawn("ICON-ArrowRightLeft", cx).is_none());

        // A file open beside it.
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(workspace::item::test::TestItem::new);
            workspace.add_item_to_active_pane(Box::new(item), None, false, window, cx)
        });
        focus_terminal(cx);
        let swap = drawn("ICON-ArrowRightLeft", cx).expect("the swap button");
        let zoom = drawn("ICON-Maximize", cx).expect("the zoom button");
        let hide = drawn("ICON-HideTerminalColumn", cx).expect("the hide button");
        assert!(zoom.right() <= swap.left(), "{zoom:?} {swap:?}");
        assert!(swap.right() <= hide.left(), "{swap:?} {hide:?}");
        assert_eq!(swap.size, hide.size);

        // Not in a pane without the focus.
        let editor_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        editor_pane.update_in(cx, |pane, window, cx| {
            window.focus(&pane.focus_handle(cx), cx)
        });
        assert!(drawn("ICON-ArrowRightLeft", cx).is_none());

        // Nor while the terminal is zoomed.
        focus_terminal(cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.toggle_zoom(&workspace::ToggleZoom, window, cx)
        });
        focus_terminal(cx);
        assert!(pane.read_with(cx, |pane, _| pane.is_zoomed()));
        assert!(drawn("ICON-ArrowRightLeft", cx).is_none());
        pane.update_in(cx, |pane, window, cx| {
            pane.toggle_zoom(&workspace::ToggleZoom, window, cx)
        });
        focus_terminal(cx);
        assert!(drawn("ICON-ArrowRightLeft", cx).is_some());

        // Nor in other layouts.
        let set_layout = |layout: settings::BottomDockLayout, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.workspace.bottom_dock_layout = Some(layout);
                    });
                })
            });
        };
        set_layout(settings::BottomDockLayout::Contained, cx);
        focus_terminal(cx);
        assert!(drawn("ICON-Maximize", cx).is_some());
        assert!(drawn("ICON-ArrowRightLeft", cx).is_none());
        set_layout(settings::BottomDockLayout::TerminalFirst, cx);
        focus_terminal(cx);

        let terminal = terminal_view.read_with(cx, |view, _| view.terminal().clone());
        let size = |cx: &mut VisualTestContext| {
            terminal.read_with(cx, |terminal, _| {
                let bounds = terminal.last_content.terminal_bounds;
                (bounds.num_columns(), bounds.num_lines(), bounds.bounds.size)
            })
        };
        let before = size(cx);
        assert!(before.0 > 0 && before.1 > 0, "{before:?}");

        // A click swaps; another swaps back.
        for (side, hide_icon, other_hide_icon) in [
            (
                settings::TerminalColumnSide::Right,
                "ICON-HideTerminalColumnRight",
                "ICON-HideTerminalColumn",
            ),
            (
                settings::TerminalColumnSide::Left,
                "ICON-HideTerminalColumn",
                "ICON-HideTerminalColumnRight",
            ),
        ] {
            let swap = drawn("ICON-ArrowRightLeft", cx).expect("the swap button");
            cx.simulate_click(swap.center(), Modifiers::none());
            cx.run_until_parked();
            assert_eq!(
                cx.update(|_, cx| {
                    workspace::WorkspaceSettings::get_global(cx).terminal_column_side
                }),
                side
            );
            let text = SettingsStore::load_settings(&fs).await.unwrap();
            let file: serde_json::Value = settings::parse_json_with_comments(&text).unwrap();
            assert_eq!(
                file["terminal_column_side"],
                serde_json::to_value(side).unwrap()
            );
            assert_eq!(
                file["bottom_dock_layout"],
                serde_json::json!("terminal_first")
            );

            let column = drawn("terminal-first-terminal", cx).expect("the terminal column");
            let editor = drawn("terminal-first-editor", cx).expect("the editor area");
            assert_eq!(
                column.left() > editor.left(),
                side == settings::TerminalColumnSide::Right,
                "{side:?}"
            );
            assert!(terminal_focused(cx), "{side:?}: the terminal keeps the focus");
            assert!(drawn(hide_icon, cx).is_some(), "{side:?}");
            assert!(drawn(other_hide_icon, cx).is_none(), "{side:?}");
            assert_eq!(size(cx), before, "{side:?}: the same rows and columns");
        }

        // At every width, also where the terminal's share ends on half a
        // pixel and a pixel would be a column: the program gets no resize.
        cx.simulate_scale_factor_change(1.);
        for width in 1000..1040 {
            cx.simulate_resize(gpui::size(px(width as f32), px(700.)));
            let mut sizes = Vec::new();
            for side in [
                settings::TerminalColumnSide::Left,
                settings::TerminalColumnSide::Right,
                settings::TerminalColumnSide::Left,
            ] {
                cx.update(|_, cx| {
                    SettingsStore::update_global(cx, |store, cx| {
                        store.update_user_settings(cx, |settings| {
                            settings.workspace.terminal_column_side = Some(side);
                        });
                    })
                });
                drawn("terminal-first-terminal", cx).expect("the terminal column");
                sizes.push(size(cx));
            }
            assert_eq!(sizes[0], sizes[1], "{width}: moved to the right");
            assert_eq!(sizes[1], sizes[2], "{width}: moved back to the left");
        }
    }

    // SOLO: with the terminal column and the editor each split in two, Left
    // and Right go through the panes of one before the other, in the order
    // they're shown, with the column on either side.
    #[gpui::test]
    async fn test_terminal_first_navigation_through_split_terminals(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        set_bottom_dock_layout(cx, settings::BottomDockLayout::TerminalFirst);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal_from_empty_state(window, cx)
        });
        cx.run_until_parked();
        split_terminal_pane(&terminal_panel, SplitDirection::Right, SplitTrigger::Action, cx);
        let (_, terminal_1, terminal_2) = split_layout(&terminal_panel, cx);
        let (editor_1, editor_2) = workspace.update_in(cx, |workspace, window, cx| {
            let first = workspace.active_pane().clone();
            first.update(cx, |pane, cx| {
                let item = cx.new(workspace::item::test::TestItem::new);
                pane.add_item(Box::new(item), true, false, None, window, cx)
            });
            let second = workspace.split_pane(first.clone(), SplitDirection::Right, window, cx);
            second.update(cx, |pane, cx| {
                let item = cx.new(workspace::item::test::TestItem::new);
                pane.add_item(Box::new(item), true, false, None, window, cx)
            });
            (first, second)
        });
        drawn("terminal-first-editor", cx).expect("the editor area");

        let panes = [
            ("terminal 1", terminal_1.clone()),
            ("terminal 2", terminal_2),
            ("editor 1", editor_1.clone()),
            ("editor 2", editor_2),
        ];
        let focused = |cx: &mut VisualTestContext| -> &'static str {
            cx.update(|window, cx| {
                panes
                    .iter()
                    .find(|(_, pane)| pane.focus_handle(cx).contains_focused(window, cx))
                    .map_or("nothing", |(name, _)| *name)
            })
        };
        let focus = |pane: &Entity<Pane>, cx: &mut VisualTestContext| {
            pane.update_in(cx, |pane, window, cx| pane.focus_active_item(window, cx));
            cx.run_until_parked();
        };
        let walk = |right: bool, stops: &[&str], context: &str, cx: &mut VisualTestContext| {
            for stop in stops {
                if right {
                    cx.dispatch_action(ActivatePaneRight);
                } else {
                    cx.dispatch_action(ActivatePaneLeft);
                }
                cx.run_until_parked();
                assert_eq!(focused(cx), *stop, "{context}");
            }
        };

        // The terminal column on the left.
        focus(&editor_1, cx);
        focus(&terminal_1, cx);
        walk(
            true,
            &["terminal 2", "editor 1", "editor 2", "editor 2"],
            "left",
            cx,
        );
        walk(
            false,
            &["editor 1", "terminal 2", "terminal 1", "terminal 1"],
            "left",
            cx,
        );

        // On the right.
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.terminal_column_side =
                        Some(settings::TerminalColumnSide::Right);
                });
            })
        });
        drawn("terminal-first-editor", cx).expect("the editor area");
        focus(&editor_1, cx);
        walk(
            true,
            &["editor 2", "terminal 1", "terminal 2", "terminal 2"],
            "right",
            cx,
        );
        walk(
            false,
            &["terminal 1", "editor 2", "editor 1", "editor 1"],
            "right",
            cx,
        );
    }

    pub fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            // Solo opens the terminal at startup; these tests count terminals
            // from an empty panel.
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().starts_open = Some(false);
            });
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }
}
