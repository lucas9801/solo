//! SOLO: which pane voice input's recording floats over. A terminal shows its
//! own, as long as it's on screen; for anything else, and once that is in a
//! tab that isn't shown or below a zoomed pane, exactly one pane does.

use gpui::{
    Context, Entity, EntityId, Focusable as _, IntoElement, ParentElement as _, Rems, Styled as _,
    Subscription, Window, canvas, div, rems,
};

use crate::{Pane, Workspace};

/// How far up notifications are while a recording goes on, so that they don't
/// cover it at the bottom of the window: neither the bar that floats over a
/// pane nor the lowest row of a terminal, unless that is an input with three
/// lines or more.
pub(crate) const ROOM_BELOW_NOTIFICATIONS: Rems = rems(4.);

/// Keeps the recording on screen as it starts and ends, and as tabs, panes
/// and workspaces change while it goes on.
pub(crate) fn follow(window: &mut Window, cx: &mut Context<Workspace>) -> Vec<Subscription> {
    let Some(voice_input) = voice_input::global(cx) else {
        return Vec::new();
    };
    let workspace = cx.weak_entity();
    vec![
        cx.observe_in(&voice_input, window, |workspace, _, window, cx| {
            workspace.place_voice_recording(window, cx)
        }),
        window.on_frame_drawn(cx, move |window, cx| {
            if voice_input.read(cx).recording_for().is_some() {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.place_voice_recording(window, cx)
                    })
                    .ok();
            }
        }),
    ]
}

impl Workspace {
    pub(crate) fn is_recording_voice(&self, window: &Window, cx: &Context<Self>) -> bool {
        voice_input::global(cx).is_some_and(|voice_input| {
            voice_input
                .read(cx)
                .recording_for()
                .is_some_and(|view| view.window == window.window_handle())
        })
    }

    fn place_voice_recording(&mut self, window: &Window, cx: &mut Context<Self>) {
        let pane = self
            .pane_for_voice_recording(window, cx)
            .map(|pane| pane.downgrade());
        if self.voice_recording_pane != pane {
            self.voice_recording_pane = pane;
            cx.notify();
        }
    }

    /// The recording over its pane. The workspace draws it, not the pane: it
    /// changes many times a second, and with a pane everything in it is drawn
    /// again. The workspace is drawn with every frame, and as this reads the
    /// state of voice input, each of its changes draws one.
    pub(crate) fn render_voice_recording(&self) -> Option<impl IntoElement + use<>> {
        let pane = self.voice_recording_pane.clone()?;
        Some(
            canvas(
                move |_, window, cx| {
                    // The panes have their place in this frame by now.
                    let bounds = pane.upgrade()?.read(cx).content_bounds();
                    let bar = voice_input::floating_bar(Some(bounds.size.width), window, cx)?;
                    let mut bar = div()
                        .relative()
                        .w(bounds.size.width)
                        .h(bounds.size.height)
                        .child(bar)
                        .into_any_element();
                    bar.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    Some(bar)
                },
                |_, bar, window, cx| {
                    if let Some(mut bar) = bar {
                        bar.paint(window, cx);
                    }
                },
            )
            .absolute()
            .size_full(),
        )
    }

    /// The pane with what is being recorded for, or the one in use when that
    /// isn't on screen.
    fn pane_for_voice_recording(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Entity<Pane>> {
        let voice_input = voice_input::global(cx)?;
        let view = voice_input.read(cx).recording_for()?;
        if view.window != window.window_handle() {
            return None;
        }
        // What is below a zoomed pane or panel is drawn, too.
        let zoomed = self
            .zoomed
            .as_ref()
            .and_then(|zoomed| zoomed.upgrade())
            .map(|zoomed| zoomed.entity_id());
        let is_drawn = |view_id: EntityId| window.rendered_view_path(view_id).next().is_some();
        let is_on_screen = |view_id: EntityId| match zoomed {
            Some(zoomed) => window
                .rendered_view_path(view_id)
                .any(|view_id| view_id == zoomed),
            None => is_drawn(view_id),
        };
        // Its focus handle doesn't tell: a tab can have it, too.
        let view_is_on_screen = is_on_screen(view.entity.entity_id());
        if view_is_on_screen && view.shows_recording {
            return None;
        }

        let (on_screen, below) = self
            .all_docks()
            .into_iter()
            .flat_map(|dock| dock.read(cx).panels())
            .flat_map(|panel| panel.panes(cx))
            .chain(self.panes.iter().cloned())
            .filter(|pane| is_drawn(pane.entity_id()))
            .partition::<Vec<_>, _>(|pane| is_on_screen(pane.entity_id()));
        // A zoomed panel can be without panes. The recording shows over it
        // all the same.
        let panes = if on_screen.is_empty() {
            below
        } else {
            on_screen
        };
        panes
            .iter()
            .find(|pane| {
                view_is_on_screen && pane.focus_handle(cx).contains(&view.focus_handle, window)
            })
            .or_else(|| {
                panes
                    .iter()
                    .find(|pane| pane.read(cx).has_focus(window, cx))
            })
            .or_else(|| panes.iter().find(|pane| **pane == self.active_pane))
            .or_else(|| panes.first())
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fs::FakeFs;
    use gpui::{
        App, AppContext as _, DismissEvent, EventEmitter, FocusHandle, Focusable,
        InteractiveElement as _, Pixels, Render, TestAppContext, VisualTestContext, px, size,
    };
    use project::Project;
    use voice_input::{Destination, OriginView, Phase, test_support::install_saying};

    use super::*;
    use crate::{
        SplitDirection, ToastAction, ToastView,
        dock::{DockPosition, PanelEvent, test::TestPanel},
        item::test::TestItem,
        notifications::{Notification, NotificationId, SuppressEvent},
        tests::init_test,
    };

    async fn workspace_with_voice_input(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            install_saying("hello", cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx))
    }

    fn add_item(
        workspace: &Entity<Workspace>,
        pane: usize,
        cx: &mut VisualTestContext,
    ) -> Entity<TestItem> {
        let item = workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(TestItem::new);
            let pane = workspace.panes[pane].clone();
            workspace.add_item(pane, Box::new(item.clone()), None, true, true, window, cx);
            item
        });
        cx.run_until_parked();
        item
    }

    /// Starts voice input for `item`, or ends it.
    fn toggle(item: &Entity<TestItem>, shows_recording: bool, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let destination = Destination {
                origin: item.entity_id(),
                view: Some(OriginView {
                    window: window.window_handle(),
                    entity: item.downgrade().into(),
                    focus_handle: item.focus_handle(cx),
                    shows_recording,
                }),
                deliver: Box::new(|_, _| {}),
            };
            voice_input::toggle(None, || Some(destination), cx);
        });
        cx.run_until_parked();
    }

    fn phase(cx: &mut VisualTestContext) -> Option<Phase> {
        cx.update(|_, cx| voice_input::global(cx).map(|voice| voice.read(cx).phase().clone()))
    }

    /// The panes a recording floats over, by their place among the panes.
    fn floats_over(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<usize> {
        let panes = workspace.read_with(cx, |workspace, _| {
            workspace
                .panes
                .iter()
                .enumerate()
                .filter(|(_, pane)| workspace.voice_recording_pane == Some(pane.downgrade()))
                .map(|(ix, _)| ix)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            cx.debug_bounds("voice-floating-bar").is_some(),
            !panes.is_empty()
        );
        panes
    }

    #[gpui::test]
    async fn test_a_recording_shows_in_the_pane_it_is_for(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let first = add_item(&workspace, 0, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            workspace.split_pane(pane, SplitDirection::Right, window, cx);
        });
        add_item(&workspace, 1, cx);
        assert_eq!(floats_over(&workspace, cx), [] as [usize; 0]);

        // In the pane with what it is for, whichever has the focus.
        toggle(&first, false, cx);
        assert_eq!(floats_over(&workspace, cx), [0]);
        let bar = cx.debug_bounds("voice-floating-bar").expect("the bar");
        let pane = workspace
            .read_with(cx, |workspace, _| {
                workspace.bounding_box_for_pane(&workspace.panes[0])
            })
            .expect("the pane's bounds");
        assert!(pane.contains(&bar.origin), "{bar:?} in {pane:?}");
        assert!(pane.contains(&bar.bottom_right()), "{bar:?} in {pane:?}");

        // It goes once the recording ends.
        toggle(&first, false, cx);
        assert_eq!(floats_over(&workspace, cx), [] as [usize; 0]);
    }

    #[gpui::test]
    async fn test_a_recording_stays_on_screen_in_another_tab(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let terminal = add_item(&workspace, 0, cx);

        // What it is for shows it itself, while it's on screen.
        toggle(&terminal, true, cx);
        assert_eq!(floats_over(&workspace, cx), [] as [usize; 0]);
        add_item(&workspace, 0, cx);
        assert_eq!(floats_over(&workspace, cx), [0]);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&terminal, true, true, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(floats_over(&workspace, cx), [] as [usize; 0]);
    }

    // What is below a zoomed pane is drawn, but can't be seen.
    #[gpui::test]
    async fn test_a_recording_shows_over_a_zoomed_pane(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let first = add_item(&workspace, 0, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            workspace.split_pane(pane, SplitDirection::Right, window, cx);
        });
        let second = add_item(&workspace, 1, cx);
        let toggle_zoom = |zoomed: bool, cx: &mut VisualTestContext| {
            let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
            pane.update_in(cx, |pane, window, cx| {
                pane.toggle_zoom(&Default::default(), window, cx)
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, _| {
                assert_eq!(workspace.zoomed.is_some(), zoomed);
            });
        };

        // The panes it floats over before one is zoomed, and then.
        let cases: [(_, _, Vec<usize>, Vec<usize>); 4] = [
            (&first, true, vec![], vec![1]),
            (&first, false, vec![0], vec![1]),
            // In the zoomed pane itself.
            (&second, true, vec![], vec![]),
            (&second, false, vec![1], vec![1]),
        ];
        for (item, shows_recording, before, over_zoomed) in cases {
            toggle(item, shows_recording, cx);
            assert_eq!(floats_over(&workspace, cx), before);
            toggle_zoom(true, cx);
            assert_eq!(floats_over(&workspace, cx), over_zoomed);
            toggle_zoom(false, cx);
            assert_eq!(floats_over(&workspace, cx), before);
            toggle(item, shows_recording, cx);
            assert_eq!(phase(cx), Some(Phase::Idle));
        }
    }

    #[gpui::test]
    async fn test_a_recording_shows_over_a_zoomed_panel(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let item = add_item(&workspace, 0, cx);
        // It has no panes.
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
            panel
        });
        cx.run_until_parked();

        for shows_recording in [true, false] {
            toggle(&item, shows_recording, cx);
            panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, _| assert!(workspace.zoomed.is_some()));
            assert_eq!(floats_over(&workspace, cx), [0]);
            panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomOut));
            cx.run_until_parked();
            assert_eq!(floats_over(&workspace, cx).is_empty(), shows_recording);
            toggle(&item, shows_recording, cx);
        }
    }

    /// A notification or toast.
    struct Cover {
        size: Pixels,
        focus_handle: FocusHandle,
    }

    impl Cover {
        fn new(size: Pixels, cx: &mut App) -> Entity<Self> {
            cx.new(|cx| Self {
                size,
                focus_handle: cx.focus_handle(),
            })
        }
    }

    impl Render for Cover {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .debug_selector(|| "cover".into())
                .w(self.size)
                .h(self.size)
                .flex_none()
                .occlude()
        }
    }

    impl Focusable for Cover {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl EventEmitter<DismissEvent> for Cover {}
    impl EventEmitter<SuppressEvent> for Cover {}
    impl Notification for Cover {}
    impl ToastView for Cover {
        fn action(&self) -> Option<ToastAction> {
            None
        }
    }

    #[gpui::test]
    async fn test_a_recording_shows_over_notifications_and_toasts(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let item = add_item(&workspace, 0, cx);
        // Notifications make room at the bottom, but not in a pane above.
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            workspace.split_pane(pane, SplitDirection::Down, window, cx);
        });
        cx.simulate_resize(size(px(600.), px(400.)));
        let id = NotificationId::unique::<Cover>();
        for is_toast in [false, true] {
            workspace.update_in(cx, |workspace, _, cx| {
                let cover = Cover::new(px(2000.), cx);
                if is_toast {
                    workspace.toggle_status_toast(cover, cx);
                } else {
                    workspace.show_notification(id.clone(), cx, |_| cover);
                }
            });
            toggle(&item, false, cx);
            assert!(matches!(phase(cx), Some(Phase::Listening { .. })));
            let cancel = cx.debug_bounds("voice-cancel").expect("the bar");
            cx.simulate_click(cancel.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(phase(cx), Some(Phase::Idle), "below a toast: {is_toast}");
            workspace.update_in(cx, |workspace, _, cx| {
                workspace.dismiss_notification(&id, cx)
            });
        }
    }

    #[gpui::test]
    async fn test_notifications_make_room_for_a_recording(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let item = add_item(&workspace, 0, cx);
        workspace.update_in(cx, |workspace, _, cx| {
            workspace.show_notification(NotificationId::unique::<Cover>(), cx, |cx| {
                Cover::new(px(50.), cx)
            });
        });
        cx.run_until_parked();
        let before = cx.debug_bounds("cover").expect("the notification");

        for shows_recording in [true, false] {
            toggle(&item, shows_recording, cx);
            let cover = cx.debug_bounds("cover").expect("the notification");
            assert!(cover.bottom() < before.bottom() - px(40.), "{cover:?}");
            let bar = cx.debug_bounds("voice-floating-bar");
            assert_eq!(bar.is_some(), !shows_recording);
            if let Some(bar) = bar {
                assert!(cover.bottom() < bar.top(), "{cover:?} on {bar:?}");
            }
            toggle(&item, shows_recording, cx);
            assert_eq!(cx.debug_bounds("cover"), Some(before));
        }
    }

    #[gpui::test]
    async fn test_a_recording_ends_when_what_it_is_for_closes(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        add_item(&workspace, 0, cx);
        for shows_recording in [true, false] {
            let item = add_item(&workspace, 0, cx);
            toggle(&item, shows_recording, cx);
            workspace.update_in(cx, |workspace, window, cx| {
                let pane = workspace.active_pane().clone();
                pane.update(cx, |pane, cx| {
                    pane.remove_item(item.entity_id(), false, false, window, cx)
                });
            });
            drop(item);
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            assert_eq!(phase(cx), Some(Phase::Idle));
            assert_eq!(floats_over(&workspace, cx), [] as [usize; 0]);
        }
    }

    // In the first frame too: nothing else has to happen for it to fit.
    #[gpui::test]
    async fn test_the_floating_bar_fits_into_a_narrow_pane(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let item = add_item(&workspace, 0, cx);
        cx.simulate_resize(size(px(1000.), px(600.)));
        cx.run_until_parked();
        toggle(&item, false, cx);
        let whole = cx.debug_bounds("voice-floating-bar").expect("the bar");
        assert!(cx.debug_bounds("voice-cancel").is_some());
        toggle(&item, false, cx);

        let width = whole.size.width + px(20.);
        cx.simulate_resize(size(width, px(600.)));
        cx.run_until_parked();
        toggle(&item, false, cx);
        let bar = cx.debug_bounds("voice-floating-bar").expect("the bar");
        assert!(bar.left() >= px(15.), "{bar:?}");
        assert!(bar.right() <= width - px(15.), "{bar:?} in {width:?}");
        assert!(cx.debug_bounds("voice-cancel").is_none());
        assert!(cx.debug_bounds("voice-stop").is_some());
    }

    #[gpui::test]
    async fn test_the_floating_bar_cancels_without_taking_the_focus(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace_with_voice_input(cx).await;
        let item = add_item(&workspace, 0, cx);
        toggle(&item, false, cx);
        let focused = cx.update(|window, cx| window.focused(cx));

        let cancel = cx.debug_bounds("voice-cancel").expect("it can be cancelled");
        cx.simulate_click(cancel.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(floats_over(&workspace, cx), [] as [usize; 0]);
        assert_eq!(cx.update(|window, cx| window.focused(cx)), focused);
        assert_eq!(phase(cx), Some(Phase::Idle));
    }
}
