//! A tab of Solo's browser in the editor area.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use editor::{Editor, EditorEvent};
use futures::{StreamExt as _, channel::mpsc};
use gpui::{
    Action as _, AnyElement, App, Bounds, ClipboardItem, Context, DismissEvent, Element, ElementId,
    Entity, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hitbox, HitboxBehavior,
    HitboxId, Image, ImageFormat, InspectorElementId, IntoElement, LayoutId, ObjectFit,
    ParentElement, Pixels, Rems, Render, SharedString, Styled, Subscription, Task, TextRun,
    WeakEntity, Window, actions, div, img, prelude::*, px, rems,
};
use project::Project;
use settings::Settings as _;
use ui::{
    ButtonSize, ButtonStyle, ContextMenu, Icon, IconButton, IconName, IconSize, Label, LabelSize,
    PopoverMenu, TextSize, Tooltip, prelude::*,
};
use util::{ResultExt as _, i18n::tr};
use workspace::{
    ItemId, OpenOptions, OpenVisible, Workspace, WorkspaceId,
    item::{Item, ItemEvent, SerializableItem, TabContentParams, TabTooltipContent},
};

use solo_actions::agent_terminal::{
    PageComment, PageSource, SendPageCommentsToAgent, SendPageReportToAgent,
};

use crate::{
    address::{
        OpenTab, Suggestion, SuggestionSource, display_address, history_title, normalize_address,
        same_page, site_of, suggest,
    },
    agent_browser::{Access, AgentState, NavigationState},
    annotate::{ShotEditor, ShotEvent, ShotPicture},
    host::{EnvironmentConfig, ForwardedKeys, Host, HostEvent, NewWindowRequest, Profile},
    page_log::{self, PageLog},
    persistence::{BrowserDb, BrowsingHistory, SiteZoom},
    pick::{PickedElement, resolve_source, short_text, truncate_html, unique_selector},
    screenshot::{self, CaptureMode},
};

actions!(
    browser,
    [
        /// Goes back to the previous page.
        GoBack,
        /// Goes forward to the next page.
        GoForward,
        /// Reloads the page.
        Reload,
        /// Reloads the page without using the cache.
        HardReload,
        /// Moves focus to the address bar.
        FocusAddressBar,
        /// Opens the developer tools for the page.
        OpenDevTools,
        /// Finds text in the page.
        FindInPage,
        /// Opens the page in the system browser.
        OpenInSystemBrowser,
        /// Copies the page's address.
        CopyUrl,
        /// Starts or stops picking elements on the page to comment on.
        TogglePick,
        /// Sends the comments on the page's elements to the agent used last.
        SendCommentsToAgent,
        /// Takes a screenshot of what the page shows now, to mark up.
        CaptureVisible,
        /// Takes a screenshot of the whole page, to mark up.
        CaptureFullPage,
        /// Takes a screenshot of an area of the page that you frame.
        CaptureRegion,
        /// Shares the tab with the agents in this project's terminals, or stops sharing it.
        ToggleAgentSharing,
    ]
);

/// A comment being written on a picked element, shown over the page.
struct CommentPopup {
    /// The comment being changed, or `None` for a new one.
    index: Option<usize>,
    draft: PageComment,
    editor: Entity<Editor>,
    /// Where the element is, relative to the page area.
    anchor: gpui::Point<Pixels>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Viewport {
    #[default]
    Desktop,
    Tablet,
    Phone,
}

impl Viewport {
    fn size(self) -> Option<(f32, f32)> {
        match self {
            Viewport::Desktop => None,
            Viewport::Tablet => Some((768., 1024.)),
            Viewport::Phone => Some((390., 844.)),
        }
    }
}

/// A screenshot being marked up, shown over the page.
struct ShotState {
    /// The page it is of, when it was taken.
    url: String,
    editor: Entity<ShotEditor>,
    _subscription: Subscription,
}

pub(crate) enum HostState {
    Starting,
    Ready,
    /// No WebView2 runtime, or the page could not be created.
    Unavailable {
        runtime_missing: bool,
        error: String,
    },
}

pub enum BrowserEvent {
    TitleChanged,
    /// Only the tab's icon changed: nothing to save.
    IconChanged,
}

pub struct BrowserView {
    focus_handle: FocusHandle,
    address_editor: Entity<Editor>,
    url: String,
    pub(crate) title: Option<String>,
    can_go_back: bool,
    can_go_forward: bool,
    pub(crate) loading: bool,
    /// How many page loads started, for tools that wait for one.
    pub(crate) nav_count: u64,
    viewport: Viewport,
    applied_viewport: Option<(i32, i32)>,
    pub(crate) state: HostState,
    pub(crate) host: Option<Rc<Host>>,
    forwarded: Rc<RefCell<ForwardedKeys>>,
    surface_hitbox: Rc<Cell<Option<HitboxId>>>,
    pub(crate) surface_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(crate) workspace: WeakEntity<Workspace>,
    /// Whose browsing data the page uses.
    pub(crate) profile: Profile,
    /// What agents may do with this tab, what they're doing, their questions.
    pub(crate) agent: AgentState,
    /// What the web view's navigation guard looks at.
    pub(crate) nav_guard: Rc<RefCell<NavigationState>>,
    #[cfg(test)]
    pub(crate) test_page: Option<Rc<dyn crate::host::PageControl>>,
    picking: bool,
    /// The newest click of the pick script that was taken in.
    last_pick_seq: u64,
    comments: Vec<PageComment>,
    popup: Option<CommentPopup>,
    /// The page's own icon; the globe until the page has told one.
    favicon: Option<Arc<Image>>,
    /// The site the zoom below belongs to (see [`site_of`]).
    zoom_site: Option<String>,
    zoom_percent: u32,
    suggestions: Vec<Suggestion>,
    /// The open tabs the suggestions came from, by `SuggestionSource::OpenTab`.
    suggestion_tabs: Vec<WeakEntity<BrowserView>>,
    /// The address last counted as a visit: loading it again (a reload, or a
    /// tab restored at start) does not count again.
    counted_url: Option<String>,
    /// The zoom this view asked the web view for and has not heard back
    /// about: the change that comes is not the person's.
    programmatic_zoom: Option<u32>,
    #[cfg(test)]
    zoom_requests: Vec<u32>,
    selected_suggestion: Option<usize>,
    address_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The page's console errors and failed requests.
    page_log: PageLog,
    /// Whether the page's errors go along with comments and screenshots.
    attach_errors: bool,
    shot: Option<ShotState>,
    /// A screenshot is being taken.
    capturing: bool,
    /// What `show_error` was asked to show, for tests to look at.
    #[cfg(test)]
    shown_errors: Vec<SharedString>,
    /// Counts the times the web view's own history was cleared, standing
    /// in for a web view, which tests don't have.
    #[cfg(test)]
    web_view_history_clears: Option<Rc<Cell<usize>>>,
    _subscriptions: Vec<Subscription>,
    _events_task: Option<Task<()>>,
}

impl BrowserView {
    pub fn new(
        url: Option<String>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with(
            url,
            None,
            workspace,
            Profile::User,
            Access::None,
            window,
            cx,
        )
    }

    /// An empty tab an agent opened: it uses the agents' own browsing data.
    pub(crate) fn for_agent(
        agent: String,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with(
            None,
            None,
            workspace,
            Profile::Agent,
            Access::Opened { agent },
            window,
            cx,
        )
    }

    /// The page `web_read` reads in: the agents' browsing data, never added to
    /// a pane or listed to agents, and it goes to any website without asking
    /// (it only reads). It doesn't download files, or open other windows.
    pub(crate) fn for_reading(
        agent: String,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::for_agent(agent, workspace, window, cx);
        view.agent.reading = true;
        view.nav_guard.borrow_mut().allow_all = true;
        if let Some(host) = &view.host {
            host.refuse_downloads();
        }
        view
    }

    /// A tab for a window another page opened; it keeps the opener's browsing
    /// data, and the agents' access to it.
    pub(crate) fn for_new_window(
        request: NewWindowRequest,
        workspace: WeakEntity<Workspace>,
        profile: Profile,
        access: Access,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let url = request.url.clone();
        Self::new_with(
            Some(url),
            Some(request),
            workspace,
            profile,
            access,
            window,
            cx,
        )
    }

    /// A tab restored after a restart. One the agents' browsing data belongs
    /// to is restored as one, with no access for agents.
    pub(crate) fn restored(
        url: Option<String>,
        profile: Profile,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with(url, None, workspace, profile, Access::None, window, cx)
    }

    fn new_with(
        url: Option<String>,
        adopt: Option<NewWindowRequest>,
        workspace: WeakEntity<Workspace>,
        profile: Profile,
        access: Access,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        SiteZoom::ensure_global(cx);
        BrowsingHistory::ensure_global(cx);
        let focus_handle = cx.focus_handle();
        let address_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(tr("Enter an address", "输入网址"), window, cx);
            if let Some(url) = &url {
                editor.set_text(display_address(url), window, cx);
            }
            editor
        });

        let mut subscriptions = vec![
            cx.subscribe_in(&address_editor, window, Self::on_address_event),
            cx.on_focus(&focus_handle, window, |this, _, cx| {
                this.refresh_forwarded_keys(cx);
                if let Some(host) = &this.host {
                    host.focus();
                }
            }),
            cx.on_blur(&focus_handle, window, |this, window, _| {
                if let Some(host) = &this.host
                    && window.is_window_active()
                {
                    host.release_focus();
                }
            }),
        ];

        let surface_hitbox = Rc::new(Cell::new(None));
        let surface_bounds = Rc::new(Cell::new(None));
        let forwarded = Rc::new(RefCell::new(ForwardedKeys::default()));
        let (tx, mut rx) = mpsc::unbounded();

        let nav_guard = Rc::new(RefCell::new(NavigationState::new(
            profile == Profile::Agent,
            access.usable(),
        )));
        let guard: crate::host::NavigationGuard = {
            let nav_guard = nav_guard.clone();
            Rc::new(move |url, user_initiated| {
                nav_guard.borrow_mut().permits(url, user_initiated)
            })
        };
        let (state, host) = match crate::host::runtime_available().and_then(|()| {
            Host::new(
                window,
                &environment_config(cx),
                profile,
                url.clone(),
                adopt,
                tx,
                forwarded.clone(),
                Some(guard),
            )
        }) {
            Ok(host) => (HostState::Starting, Some(Rc::new(host))),
            Err(error) => (
                HostState::Unavailable {
                    runtime_missing: crate::host::runtime_available().is_err(),
                    error: format!("{error:#}"),
                },
                None,
            ),
        };

        let events_task = host.as_ref().map(|_| {
            cx.spawn_in(window, async move |this, cx| {
                while let Some(event) = rx.next().await {
                    if this
                        .update_in(cx, |this, window, cx| {
                            this.handle_host_event(event, window, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });

        if let Some(host) = &host {
            let host = Rc::downgrade(host);
            let surface_hitbox = surface_hitbox.clone();
            subscriptions.push(window.on_frame_drawn(cx, move |window, _| {
                let Some(host) = host.upgrade() else {
                    return;
                };
                let viewport = window.viewport_size();
                let placement = surface_hitbox
                    .get()
                    .and_then(|id| window.hitbox_occlusion(id))
                    .map(|(bounds, mut holes)| {
                        // A modal's backdrop spans the whole window: keep the
                        // page visible around the modal. Clicking the page then
                        // moves focus, which closes the modal like a click on
                        // the backdrop would.
                        holes.retain(|hole| {
                            hole.size.width < viewport.width || hole.size.height < viewport.height
                        });
                        (bounds, holes)
                    });
                host.place(placement, window.scale_factor());
            }));
            subscriptions.push(cx.observe_window_bounds(window, |this, _, _| {
                if let Some(host) = &this.host {
                    host.parent_moved();
                }
            }));
        }

        crate::agent_browser::register(cx.weak_entity(), cx);
        #[cfg(test)]
        let test_page = crate::agent_browser::new_test_page();

        let view = Self {
            focus_handle,
            address_editor,
            url: url.unwrap_or_default(),
            title: None,
            can_go_back: false,
            can_go_forward: false,
            loading: false,
            nav_count: 0,
            viewport: Viewport::Desktop,
            applied_viewport: None,
            state,
            host,
            forwarded,
            surface_hitbox,
            surface_bounds,
            workspace,
            profile,
            nav_guard,
            agent: AgentState::with_access(access),
            #[cfg(test)]
            test_page,
            picking: false,
            last_pick_seq: 0,
            comments: Vec::new(),
            popup: None,
            favicon: None,
            zoom_site: None,
            zoom_percent: 100,
            suggestions: Vec::new(),
            suggestion_tabs: Vec::new(),
            counted_url: None,
            programmatic_zoom: None,
            #[cfg(test)]
            zoom_requests: Vec::new(),
            selected_suggestion: None,
            address_bounds: Rc::new(Cell::new(None)),
            page_log: PageLog::default(),
            attach_errors: true,
            shot: None,
            capturing: false,
            #[cfg(test)]
            shown_errors: Vec::new(),
            #[cfg(test)]
            web_view_history_clears: None,
            _subscriptions: subscriptions,
            _events_task: events_task,
        };
        register_tab(cx.weak_entity(), cx);
        view
    }

    /// Opens `url` for an agent's tool, which has no window to give.
    pub(crate) fn navigate_for_agent(&mut self, url: String, cx: &mut Context<Self>) {
        self.nav_guard.borrow_mut().expect(&url);
        self.url = url.clone();
        #[cfg(test)]
        if let Some(page) = &self.test_page {
            page.navigate(&url);
            // The fake page loads at once, unless it's told not to.
            self.nav_count += 1;
            self.loading = page.stalls();
        }
        if let Some(host) = &self.host {
            host.navigate(&url);
        }
        cx.notify();
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn navigate(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        self.nav_guard.borrow_mut().user_typed(&url);
        self.url = url.clone();
        self.address_editor.update(cx, |editor, cx| {
            editor.set_text(display_address(&url), window, cx)
        });
        if let Some(host) = &self.host {
            host.navigate(&url);
        }
        cx.notify();
    }

    fn on_address_event(
        &mut self,
        _: &Entity<Editor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::Blurred => {
                // Show where the page is, not the half-typed text.
                let shown = display_address(&self.url);
                self.address_editor
                    .update(cx, |editor, cx| editor.set_text(shown, window, cx));
                self.clear_suggestions(cx);
            }
            EditorEvent::BufferEdited => self.refresh_suggestions(window, cx),
            _ => {}
        }
    }

    fn clear_suggestions(&mut self, cx: &mut Context<Self>) {
        if !self.suggestions.is_empty() {
            self.suggestions.clear();
            self.suggestion_tabs.clear();
            self.selected_suggestion = None;
            cx.notify();
        }
    }

    /// Lists the open tabs and visited pages that fit what is typed. Text the
    /// program put there (the page's own address) is not a question.
    fn refresh_suggestions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.address_editor.read(cx).text(cx);
        let typing = self.address_editor.focus_handle(cx).is_focused(window)
            && typed != display_address(&self.url);
        if !typing {
            self.clear_suggestions(cx);
            return;
        }
        let tabs = self.other_tabs(cx);
        let open: Vec<OpenTab> = tabs.iter().map(|(tab, _)| tab.clone()).collect();
        self.suggestions = suggest(&typed, &open, cx.global::<BrowsingHistory>().entries());
        self.suggestion_tabs = tabs.iter().map(|(_, view)| view.downgrade()).collect();
        self.selected_suggestion = None;
        cx.notify();
    }

    /// The other browser tabs of this window.
    fn other_tabs(&self, cx: &Context<Self>) -> Vec<(OpenTab, Entity<BrowserView>)> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };
        let own_id = cx.entity_id();
        workspace
            .read(cx)
            .items_of_type::<BrowserView>(cx)
            .filter(|view| view.entity_id() != own_id)
            .map(|view| {
                let tab = {
                    let page = view.read(cx);
                    OpenTab {
                        url: page.url.clone(),
                        // A page without a title is called by its address.
                        title: page
                            .title
                            .as_deref()
                            .and_then(|title| history_title(title, &page.url))
                            .unwrap_or_default(),
                    }
                };
                (tab, view)
            })
            .collect()
    }

    fn select_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.suggestions.len();
        if count == 0 {
            return;
        }
        let next = match self.selected_suggestion {
            None if delta > 0 => 0,
            None => count - 1,
            Some(current) => (current as isize + delta).rem_euclid(count as isize) as usize,
        };
        self.selected_suggestion = Some(next);
        cx.notify();
    }

    /// Opens the suggestion: switches to the tab that has it, or loads it here.
    fn choose_suggestion(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(suggestion) = self.suggestions.get(index).cloned() else {
            return;
        };
        let tab = match suggestion.source {
            SuggestionSource::OpenTab(position) => self
                .suggestion_tabs
                .get(position)
                .and_then(|tab| tab.upgrade()),
            SuggestionSource::History => None,
        };
        self.clear_suggestions(cx);
        match tab {
            Some(tab) => {
                let workspace = self.workspace.clone();
                // Not while this view is being updated: showing the tab reads it.
                window.defer(cx, move |window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.activate_item(&tab, true, true, window, cx)
                        })
                        .ok();
                });
                let shown = display_address(&self.url);
                self.address_editor
                    .update(cx, |editor, cx| editor.set_text(shown, window, cx));
            }
            None => {
                self.navigate(suggestion.url, window, cx);
                window.focus(&self.focus_handle, cx);
            }
        }
    }

    fn cancel_suggestions(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.suggestions.is_empty() {
            return false;
        }
        self.clear_suggestions(cx);
        window.focus(&self.address_editor.focus_handle(cx), cx);
        true
    }

    fn confirm_address(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.selected_suggestion {
            self.choose_suggestion(index, window, cx);
            return;
        }
        let typed = self.address_editor.read(cx).text(cx);
        match normalize_address(&typed) {
            Some(url) => {
                self.navigate(url, window, cx);
                window.focus(&self.focus_handle, cx);
            }
            None => {
                // Not an address Solo opens: leave the text for the person to fix.
                log::info!("not an address: {typed}");
            }
        }
    }

    pub(crate) fn handle_host_event(
        &mut self,
        event: HostEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            HostEvent::Ready => {
                self.state = HostState::Ready;
                self.applied_viewport = None;
                self.instrument_for_agents();
                if self.focus_handle.is_focused(window)
                    && let Some(host) = &self.host
                {
                    host.focus();
                }
            }
            HostEvent::Failed(error) => {
                log::error!("browser tab: {error}");
                self.state = HostState::Unavailable {
                    runtime_missing: false,
                    error,
                };
                self.host = None;
            }
            HostEvent::SourceChanged(url) => {
                self.url = url;
                let site = site_of(&self.url);
                if site != self.zoom_site {
                    self.zoom_site = site;
                    self.set_favicon(None, cx);
                    self.apply_site_zoom(cx);
                }
                if !self.address_editor.focus_handle(cx).is_focused(window) {
                    let shown = display_address(&self.url);
                    self.address_editor
                        .update(cx, |editor, cx| editor.set_text(shown, window, cx));
                }
                cx.emit(BrowserEvent::TitleChanged);
            }
            HostEvent::TitleChanged(title) => {
                self.title = (!title.is_empty()).then_some(title);
                if self.history_enabled()
                    && let Some(title) = &self.title
                {
                    let db = BrowserDb::global(cx);
                    cx.update_global::<BrowsingHistory, _>(|history, cx| {
                        history.set_title(&self.url, title, &db, cx)
                    });
                }
                cx.emit(BrowserEvent::TitleChanged);
            }
            HostEvent::HistoryChanged {
                can_go_back,
                can_go_forward,
            } => {
                self.can_go_back = can_go_back;
                self.can_go_forward = can_go_forward;
            }
            HostEvent::Loading(loading) => {
                self.loading = loading;
                if loading {
                    self.nav_count += 1;
                }
                if !loading {
                    // The page may have started at another zoom than the site's.
                    self.apply_site_zoom(cx);
                    // A new document starts without the emulated size, or
                    // the pick script.
                    self.applied_viewport = None;
                    if self.picking {
                        // The new document's script counts its clicks from 1.
                        self.last_pick_seq = 0;
                        self.inject_pick_script();
                    }
                }
            }
            HostEvent::NewWindow(request) => {
                if self.agent.reading {
                    // Dropping it cancels the window: nothing shows up.
                    drop(request);
                    return;
                }
                // A window a page opens while an agent works in the tab goes
                // through the same question as a page load would.
                if !self
                    .nav_guard
                    .borrow_mut()
                    .permits(&request.url, request.user_initiated)
                {
                    let url = request.url.clone();
                    drop(request);
                    self.ask_about_blocked_navigation(url, cx);
                    cx.notify();
                    return;
                }
                // Follow a window the person opened; one an agent opened shows
                // up without taking the focus.
                let focus = self.focus_handle.contains_focused(window, cx);
                let workspace = self.workspace.clone();
                let (profile, access) = (
                    self.profile,
                    crate::agent_browser::access_for_new_window(&self.agent.access),
                );
                // Not while this view is being updated: adding the tab reads it.
                window.defer(cx, move |window, cx| {
                    crate::open_new_window(&workspace, request, focus, profile, access, window, cx)
                });
            }
            HostEvent::GotFocus => {
                if !self.focus_handle.is_focused(window) {
                    window.focus(&self.focus_handle, cx);
                }
            }
            HostEvent::WebMessage(message) => self.handle_pick_message(&message, window, cx),
            HostEvent::Favicon(bytes) => {
                self.set_favicon(bytes.as_deref().and_then(favicon_image_from), cx)
            }
            HostEvent::ZoomChanged(factor) => self.zoom_changed(factor, cx),
            HostEvent::NavigationSucceeded => self.record_visit(cx),
            HostEvent::NavigationBlocked(url) => self.ask_about_blocked_navigation(url, cx),
            // The page's errors are the only thing these change, and the toolbar
            // shows them: a page can report hundreds a second, so only a change
            // to the list redraws.
            HostEvent::Navigating(url) => {
                self.page_log.navigation_started(&self.url, &url);
                return;
            }
            HostEvent::ContentLoading => {
                let before = self.page_log.len();
                self.page_log.content_loading();
                if self.page_log.len() != before {
                    cx.notify();
                }
                return;
            }
            // One event feeds both logs: the page errors every tab shows, and
            // the console and network agents read.
            HostEvent::DevTools { name, params } => {
                let page_errors_changed =
                    self.page_log
                        .apply_event(&name, &params, &page_log::time_label());
                // Only what happens while agents may use the tab is kept.
                let for_agents = self.agent.access.usable();
                if for_agents {
                    self.agent.log.record(&name, &params);
                }
                if page_errors_changed || for_agents {
                    cx.notify();
                }
                return;
            }
        }
        cx.notify();
    }

    /// Clears the history the web view keeps for this tab's profile; `false`
    /// when the tab has no web view to do it.
    fn clear_web_view_history(&self) -> bool {
        #[cfg(test)]
        if let Some(clears) = &self.web_view_history_clears {
            clears.set(clears.get() + 1);
            return true;
        }
        match &self.host {
            Some(host) => {
                host.clear_browsing_history();
                true
            }
            None => false,
        }
    }

    /// Whether the pages this tab shows go into the history.
    fn history_enabled(&self) -> bool {
        // Pages of a tab with the agents' own browsing data stay out.
        self.profile != Profile::Agent
    }

    fn record_visit(&mut self, cx: &mut Context<Self>) {
        if !self.history_enabled() {
            return;
        }
        let count_visit = self
            .counted_url
            .as_deref()
            .is_none_or(|last| !same_page(last, &self.url));
        self.counted_url = Some(self.url.clone());
        let db = BrowserDb::global(cx);
        cx.update_global::<BrowsingHistory, _>(|history, cx| {
            history.record(&self.url, self.title.as_deref(), count_visit, &db, cx)
        });
    }

    /// Replaces the page's icon, freeing the one it had.
    fn set_favicon(&mut self, favicon: Option<Arc<Image>>, cx: &mut Context<Self>) {
        if self.favicon.is_none() && favicon.is_none() {
            return;
        }
        if let Some(old) = std::mem::replace(&mut self.favicon, favicon) {
            old.remove_asset(cx);
        }
        cx.emit(BrowserEvent::IconChanged);
    }

    /// The zoom the site of this page was given (100 when none).
    fn site_zoom_percent(&self, cx: &App) -> u32 {
        self.zoom_site
            .as_deref()
            .map_or(100, |site| cx.global::<SiteZoom>().percent(site))
    }

    /// Gives the page the zoom its site was set to. A page that is not a
    /// site's (a local file, a new tab) keeps what it has.
    fn apply_site_zoom(&mut self, cx: &App) {
        if self.zoom_site.is_none() {
            return;
        }
        let wanted = self.site_zoom_percent(cx);
        if wanted != self.zoom_percent {
            self.request_zoom(wanted);
        }
    }

    fn request_zoom(&mut self, percent: u32) {
        self.programmatic_zoom = Some(percent);
        #[cfg(test)]
        self.zoom_requests.push(percent);
        if let Some(host) = &self.host {
            host.set_zoom(f64::from(percent) / 100.0);
        }
    }

    /// The page's zoom changed: by this view (see [`Self::request_zoom`]), or
    /// by the person, which is their choice for the site.
    fn zoom_changed(&mut self, factor: f64, cx: &mut Context<Self>) {
        let percent = (factor * 100.0).round().clamp(1.0, 1000.0) as u32;
        self.zoom_percent = percent;
        if self.programmatic_zoom.take() == Some(percent) {
            return;
        }
        self.remember_zoom(percent, cx);
    }

    fn remember_zoom(&mut self, percent: u32, cx: &mut Context<Self>) {
        let Some(site) = self.zoom_site.clone() else {
            return;
        };
        if cx.global::<SiteZoom>().percent(&site) == percent {
            return;
        }
        let db = BrowserDb::global(cx);
        cx.update_global::<SiteZoom, _>(|zoom, cx| zoom.remember(&site, percent, db, cx))
            .detach();
    }

    fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.zoom_percent = 100;
        self.request_zoom(100);
        self.remember_zoom(100, cx);
        cx.notify();
    }

    /// The keystrokes that go to Solo while the page has focus: anything with
    /// Ctrl or Alt, or a function key, that Solo binds, except the ones pages
    /// rely on for editing text.
    fn refresh_forwarded_keys(&self, cx: &App) {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let mut keys = std::collections::HashSet::default();
        for binding in keymap.bindings() {
            let Some(first) = binding.keystrokes().first() else {
                continue;
            };
            let modifiers = *first.modifiers();
            let key = first.key().to_string();
            if crate::keys::forward_to_solo(&modifiers, &key) {
                keys.insert((modifiers, key));
            }
        }
        self.forwarded.borrow_mut().keys = keys;
    }

    fn go_back(&mut self, _: &GoBack, _: &mut Window, _: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.go_back();
        }
    }

    fn go_forward(&mut self, _: &GoForward, _: &mut Window, _: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.go_forward();
        }
    }

    fn reload(&mut self, _: &Reload, _: &mut Window, _: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.reload(false);
        }
    }

    fn hard_reload(&mut self, _: &HardReload, _: &mut Window, _: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.reload(true);
        }
    }

    #[cfg(test)]
    pub(crate) fn address_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.address_editor.focus_handle(cx).is_focused(window)
    }

    pub fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_address_bar(&FocusAddressBar, window, cx);
    }

    fn focus_address_bar(
        &mut self,
        _: &FocusAddressBar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.address_editor.update(cx, |editor, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
        });
        window.focus(&self.address_editor.focus_handle(cx), cx);
    }

    fn open_devtools(&mut self, _: &OpenDevTools, _: &mut Window, _: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.open_devtools();
        }
    }

    fn find_in_page(&mut self, _: &FindInPage, _: &mut Window, _: &mut Context<Self>) {
        if let Some(host) = &self.host
            && !host.find()
        {
            log::warn!("this WebView2 runtime has no find API");
        }
    }

    fn open_in_system_browser(
        &mut self,
        _: &OpenInSystemBrowser,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.url.is_empty() {
            cx.open_url(&self.url);
        }
    }

    fn copy_url(&mut self, _: &CopyUrl, _: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.url.clone()));
    }

    fn set_viewport(&mut self, viewport: Viewport, cx: &mut Context<Self>) {
        self.viewport = viewport;
        self.applied_viewport = None;
        cx.notify();
    }

    /// Emulates the chosen device size in the page: called while painting,
    /// with the size the page area got.
    fn apply_viewport(&mut self, size: (i32, i32)) {
        let wanted = self.viewport.size().map(|_| size);
        let key = wanted.unwrap_or((0, 0));
        if self.applied_viewport == Some(key) || !matches!(self.state, HostState::Ready) {
            return;
        }
        self.applied_viewport = Some(key);
        let Some(host) = &self.host else {
            return;
        };
        match wanted {
            Some((width, height)) => host.call_devtools(
                "Emulation.setDeviceMetricsOverride",
                &serde_json::json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": 0,
                    "mobile": true,
                })
                .to_string(),
                Box::new(|result| {
                    if let Err(error) = result {
                        log::warn!("viewport: {error:#}");
                    }
                }),
            ),
            None => host.call_devtools(
                "Emulation.clearDeviceMetricsOverride",
                "{}",
                Box::new(|_| {}),
            ),
        }
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.focus_handle.clone();
        let viewport_button = |id: &'static str,
                               label: &'static str,
                               viewport: Viewport,
                               this: &Self,
                               cx: &mut Context<Self>| {
            Button::new(id, label)
                .label_size(LabelSize::Small)
                .style(ButtonStyle::Subtle)
                .toggle_state(this.viewport == viewport)
                .on_click(cx.listener(move |this, _, _, cx| this.set_viewport(viewport, cx)))
        };
        h_flex()
            .h(px(34.))
            .px_1p5()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                IconButton::new("browser-back", IconName::ArrowLeft)
                    .icon_size(IconSize::Small)
                    .disabled(!self.can_go_back)
                    .tooltip(Tooltip::for_action_title_in(
                        tr("Back", "后退"),
                        &GoBack,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.go_back(&GoBack, window, cx))),
            )
            .child(
                IconButton::new("browser-forward", IconName::ArrowRight)
                    .icon_size(IconSize::Small)
                    .disabled(!self.can_go_forward)
                    .tooltip(Tooltip::for_action_title_in(
                        tr("Forward", "前进"),
                        &GoForward,
                        &focus_handle,
                    ))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.go_forward(&GoForward, window, cx)),
                    ),
            )
            .child(
                div()
                    .id("browser-reload-container")
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            this.hard_reload(&HardReload, window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        IconButton::new("browser-reload", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(tr(
                                "Reload (right-click: without cache)",
                                "刷新（右键：不用缓存）",
                            )))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.reload(&Reload, window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h(px(24.))
                    .px_2()
                    .gap_2()
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().editor_background)
                    .key_context("BrowserAddressBar")
                    .on_action(cx.listener(Self::confirm_address))
                    .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| {
                        this.select_suggestion(1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &menu::SelectPrevious, _, cx| {
                        this.select_suggestion(-1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                        if !this.cancel_suggestions(window, cx) {
                            cx.propagate();
                        }
                    }))
                    .on_action(
                        cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                            if !this.cancel_suggestions(window, cx) {
                                cx.propagate();
                            }
                        }),
                    )
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.modifiers.modified() {
                            return;
                        }
                        match event.keystroke.key.as_str() {
                            "down" => this.select_suggestion(1, cx),
                            "up" => this.select_suggestion(-1, cx),
                            _ => cx.propagate(),
                        }
                    }))
                    .child({
                        let bounds = self.address_bounds.clone();
                        gpui::canvas(move |area, _, _| bounds.set(Some(area)), |_, _, _, _| {})
                            .absolute()
                            .size_full()
                    })
                    .child(div().flex_1().min_w_0().child(self.address_editor.clone()))
                    .when(self.zoom_percent != 100, |this| {
                        this.child(
                            Button::new("browser-zoom", format!("{}%", self.zoom_percent))
                                .size(ButtonSize::Compact)
                                .label_size(LabelSize::XSmall)
                                .style(ButtonStyle::Filled)
                                .tooltip(Tooltip::text(tr(
                                    "Zoom (click to reset to 100%)",
                                    "缩放（点击恢复 100%）",
                                )))
                                .on_click(cx.listener(|this, _, _, cx| this.reset_zoom(cx))),
                        )
                    }),
            )
            .when(!self.page_log.is_empty(), |this| {
                this.child(self.render_issues_button(cx))
            })
            .child(
                h_flex()
                    .gap_0p5()
                    .child(viewport_button(
                        "viewport-desktop",
                        tr("Desktop", "桌面"),
                        Viewport::Desktop,
                        self,
                        cx,
                    ))
                    .child(viewport_button(
                        "viewport-tablet",
                        tr("Tablet", "平板"),
                        Viewport::Tablet,
                        self,
                        cx,
                    ))
                    .child(viewport_button(
                        "viewport-phone",
                        tr("Phone", "手机"),
                        Viewport::Phone,
                        self,
                        cx,
                    )),
            )
            .child(
                Button::new("browser-pick", tr("Pick", "选取"))
                    .start_icon(Icon::new(IconName::Crosshair).size(IconSize::Small))
                    .label_size(LabelSize::Small)
                    .style(if self.picking {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Outlined
                    })
                    .toggle_state(self.picking)
                    .tooltip(Tooltip::text(tr(
                        "Pick elements to comment on (Esc to stop)",
                        "选取元素写批注（Esc 退出）",
                    )))
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            this.toggle_pick(&TogglePick, window, cx)
                        }),
                    ),
            )
            .child(self.render_screenshot_button())
            .when(!self.comments.is_empty(), |this| {
                this.child(
                    h_flex()
                        .child(
                            Button::new(
                                "browser-send-comments",
                                format!(
                                    "{} · {}",
                                    tr("Send to Agent", "发送给 agent"),
                                    self.comments.len()
                                ),
                            )
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .tooltip(Tooltip::text(tr(
                                "Paste the comments into the agent used last",
                                "粘贴到最近用过的 agent 的输入里",
                            )))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.send(false, window, cx)),
                            ),
                        )
                        .child(self.render_send_options(cx)),
                )
            })
            .child({
                let focus_handle = focus_handle.clone();
                let view = cx.weak_entity();
                PopoverMenu::new("browser-more")
                    .trigger_with_tooltip(
                        IconButton::new("browser-more-button", IconName::Ellipsis)
                            .icon_size(IconSize::Small),
                        Tooltip::text(tr("More", "更多")),
                    )
                    .anchor(gpui::Anchor::TopRight)
                    .menu(move |window, cx| {
                        let focus_handle = focus_handle.clone();
                        let sharing = view
                            .read_with(cx, |view, _| view.agent_access().usable())
                            .unwrap_or(false);
                        let can_share =
                            sharing || crate::BrowserSettings::get_global(cx).agent_browser;
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            menu.context(focus_handle)
                                .action(
                                    tr("Developer Tools", "开发者工具"),
                                    OpenDevTools.boxed_clone(),
                                )
                                .action(
                                    tr("Find in Page", "在页面中查找"),
                                    FindInPage.boxed_clone(),
                                )
                                .when(can_share, |menu| {
                                    menu.action(
                                        if sharing {
                                            tr("Stop Sharing with Agent", "停止共享给 agent")
                                        } else {
                                            tr("Share with Agent", "共享给 agent")
                                        },
                                        ToggleAgentSharing.boxed_clone(),
                                    )
                                })
                                .separator()
                                .action(
                                    tr("Open in System Browser", "在系统浏览器中打开"),
                                    OpenInSystemBrowser.boxed_clone(),
                                )
                                .action(tr("Copy Address", "复制网址"), CopyUrl.boxed_clone())
                        }))
                    })
            })
    }

    fn render_issues_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let count = PopoverMenu::new("browser-issues")
            .trigger_with_tooltip(
                Button::new("browser-issues-button", self.page_log.len().to_string())
                    .start_icon(
                        Icon::new(IconName::XCircle)
                            .size(IconSize::Small)
                            .color(Color::Error),
                    )
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Tinted(ui::TintColor::Error)),
                Tooltip::text(tr("Page errors", "页面报错")),
            )
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let view = view.clone();
                Some(cx.new(|cx| PageIssuesPopover::new(view, window, cx)))
            });
        div()
            .debug_selector(|| "browser-issues-count".into())
            .child(count)
    }

    fn render_screenshot_button(&self) -> impl IntoElement {
        let focus_handle = self.focus_handle.clone();
        PopoverMenu::new("browser-screenshot")
            .trigger_with_tooltip(
                Button::new("browser-screenshot-button", tr("Screenshot", "截图"))
                    .start_icon(Icon::new(IconName::Image).size(IconSize::Small))
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Outlined)
                    .disabled(self.capturing || self.shot.is_some()),
                Tooltip::text(tr(
                    "Screenshot the page, mark it up and send it to an agent",
                    "截取页面，标注后发给 agent",
                )),
            )
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let focus_handle = focus_handle.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.context(focus_handle)
                        .action(tr("Visible Area", "可见区域"), CaptureVisible.boxed_clone())
                        .action(tr("Full Page", "整页"), CaptureFullPage.boxed_clone())
                        .action(tr("Frame an Area", "框选区域"), CaptureRegion.boxed_clone())
                }))
            })
    }

    /// The menu behind the send button's arrow.
    fn render_send_options(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let attach_errors = self.attach_errors;
        PopoverMenu::new("browser-send-options")
            .trigger_with_tooltip(
                IconButton::new("browser-send-choose", IconName::ChevronDown)
                    .icon_size(IconSize::Small)
                    .style(ButtonStyle::Filled),
                Tooltip::text(tr("Send options", "发送选项")),
            )
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let view = view.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let choose = view.clone();
                    let toggle = view.clone();
                    menu.entry(
                        tr("Choose an agent…", "选择 agent…"),
                        None,
                        move |window, cx| {
                            choose
                                .update(cx, |this, cx| this.send(true, window, cx))
                                .ok();
                        },
                    )
                    .toggleable_entry(
                        tr("Attach page errors to comments", "批注附上页面报错"),
                        attach_errors,
                        ui::IconPosition::Start,
                        None,
                        move |_, cx| {
                            toggle
                                .update(cx, |this, cx| {
                                    this.attach_errors = !this.attach_errors;
                                    cx.notify();
                                })
                                .ok();
                        },
                    )
                }))
            })
    }

    /// The page's errors to send along, unless the person turned that off.
    fn issues_to_send(&self) -> Vec<solo_actions::agent_terminal::PageIssue> {
        if self.attach_errors {
            self.page_log.to_page_issues()
        } else {
            Vec::new()
        }
    }

    /// Pastes the page's errors, alone, into an agent's prompt.
    fn send_issues(&mut self, choose_terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let issues = self.page_log.to_page_issues();
        if issues.is_empty() {
            return;
        }
        window.dispatch_action(
            Box::new(SendPageReportToAgent {
                url: self.url.clone(),
                screenshot: None,
                note: String::new(),
                issues,
                choose_terminal,
            }),
            cx,
        );
    }

    fn capture_visible(&mut self, _: &CaptureVisible, window: &mut Window, cx: &mut Context<Self>) {
        self.start_capture(CaptureMode::Visible, false, window, cx);
    }

    fn capture_full_page(
        &mut self,
        _: &CaptureFullPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_capture(CaptureMode::FullPage, false, window, cx);
    }

    fn capture_region(&mut self, _: &CaptureRegion, window: &mut Window, cx: &mut Context<Self>) {
        // The area is framed on a picture of what the page shows: the page
        // itself is a separate window that Solo cannot draw on.
        self.start_capture(CaptureMode::Visible, true, window, cx);
    }

    fn start_capture(
        &mut self,
        mode: CaptureMode,
        framing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capturing || self.shot.is_some() {
            return;
        }
        let Some(host) = self
            .host
            .clone()
            .filter(|_| matches!(self.state, HostState::Ready))
        else {
            self.show_error(
                tr(
                    "The page is not ready for a screenshot",
                    "页面还没准备好，不能截图",
                ),
                cx,
            );
            return;
        };
        self.capturing = true;
        cx.notify();
        let url = self.url.clone();
        let (sender, receiver) = futures::channel::oneshot::channel();
        // Pick's outline and numbers are not part of the page.
        set_pick_hidden(&host, true);
        screenshot::capture(
            host.clone(),
            mode,
            Box::new(move |result| {
                sender.send(result).ok();
            }),
        );
        cx.spawn_in(window, async move |this, cx| {
            let timeout = cx.background_executor().timer(CAPTURE_TIMEOUT);
            let reply = futures::future::select(receiver, timeout).await;
            set_pick_hidden(&host, false);
            let picture = match reply {
                futures::future::Either::Left((Ok(Ok(json)), _)) => {
                    cx.background_spawn(async move {
                        ShotPicture::from_png(screenshot::decode_screenshot(&json)?)
                    })
                    .await
                }
                futures::future::Either::Left((Ok(Err(error)), _)) => Err(error),
                futures::future::Either::Left((Err(_), _)) => {
                    Err(anyhow::anyhow!("the page went away"))
                }
                futures::future::Either::Right(_) => {
                    Err(anyhow::anyhow!("the page did not answer"))
                }
            };
            this.update_in(cx, |this, window, cx| {
                this.capturing = false;
                match picture {
                    Ok(picture) => this.open_shot(picture, url, framing, window, cx),
                    Err(error) => {
                        log::warn!("screenshot: {error:#}");
                        this.show_error(
                            format!(
                                "{} {error:#}",
                                tr("Could not take the screenshot:", "无法截图：")
                            ),
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_shot(
        &mut self,
        picture: ShotPicture,
        url: String,
        framing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| ShotEditor::new(picture, framing, window, cx));
        let subscription = cx.subscribe_in(&editor, window, Self::on_shot_event);
        self.shot = Some(ShotState {
            url,
            editor,
            _subscription: subscription,
        });
    }

    fn on_shot_event(
        &mut self,
        _: &Entity<ShotEditor>,
        event: &ShotEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ShotEvent::Cancel => self.close_shot(window, cx),
            ShotEvent::Send {
                path,
                note,
                choose_terminal,
            } => {
                // The errors always go with a screenshot: the switch in the
                // send menu is for comments on picked elements.
                let action = SendPageReportToAgent {
                    url: self
                        .shot
                        .as_ref()
                        .map_or_else(|| self.url.clone(), |shot| shot.url.clone()),
                    screenshot: Some(path.clone()),
                    note: note.clone(),
                    issues: self.page_log.to_page_issues(),
                    choose_terminal: *choose_terminal,
                };
                self.close_shot(window, cx);
                window.dispatch_action(Box::new(action), cx);
            }
        }
    }

    fn close_shot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(shot) = self.shot.take() {
            shot.editor.read(cx).release(window);
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn show_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        struct ScreenshotErrorToast;
        let message: SharedString = message.into();
        #[cfg(test)]
        self.shown_errors.push(message.clone());
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_toast(
                    workspace::Toast::new(
                        workspace::notifications::NotificationId::unique::<ScreenshotErrorToast>(),
                        message.to_string(),
                    )
                    .autohide(),
                    cx,
                )
            })
            .ok();
    }

    fn toggle_pick(&mut self, _: &TogglePick, _: &mut Window, cx: &mut Context<Self>) {
        self.set_picking(!self.picking, cx);
    }

    fn set_picking(&mut self, picking: bool, cx: &mut Context<Self>) {
        if self.picking == picking {
            return;
        }
        self.picking = picking;
        if picking {
            self.last_pick_seq = 0;
            self.inject_pick_script();
        } else {
            self.popup = None;
            if let Some(host) = &self.host {
                host.execute_script(
                    "window.__soloPick && window.__soloPick.stop()",
                    Box::new(|_| {}),
                );
            }
        }
        cx.notify();
    }

    fn inject_pick_script(&self) {
        let Some(host) = &self.host else {
            return;
        };
        host.execute_script(
            &crate::pick::script(),
            Box::new(|result| {
                if let Err(error) = result {
                    log::warn!("pick script: {error:#}");
                }
            }),
        );
        self.update_marks();
    }

    /// Numbers the elements that have comments, found again by selector (so
    /// after a reload or a hot update too).
    fn update_marks(&self) {
        let Some(host) = &self.host else {
            return;
        };
        let marks = self
            .comments
            .iter()
            .enumerate()
            .map(|(index, comment)| {
                serde_json::json!({ "n": index + 1, "selector": comment.selector })
            })
            .collect::<Vec<_>>();
        host.execute_script(
            &format!(
                "window.__soloPick && window.__soloPick.setMarks({})",
                serde_json::Value::Array(marks)
            ),
            Box::new(|_| {}),
        );
    }

    fn handle_pick_message(&mut self, message: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(message) else {
            return;
        };
        match value["type"].as_str() {
            Some("cancel") => self.set_picking(false, cx),
            Some("mark") => {
                let anchor = rect_anchor(&value["rect"]);
                if let Some(index) = value["n"]
                    .as_u64()
                    .and_then(|n| (n as usize).checked_sub(1))
                    && let Some(comment) = self.comments.get(index).cloned()
                {
                    self.open_popup(Some(index), comment, anchor, window, cx);
                }
            }
            // Only while picking: the page can post anything else at any time.
            Some("pick") if self.picking => match serde_json::from_value::<PickedElement>(value) {
                Ok(picked) if picked.seq < self.last_pick_seq => {}
                Ok(picked) => {
                    self.last_pick_seq = picked.seq;
                    self.picked(picked, window, cx)
                }
                Err(error) => log::warn!("pick message: {error}"),
            },
            _ => {}
        }
    }

    fn picked(&mut self, picked: PickedElement, window: &mut Window, cx: &mut Context<Self>) {
        let selector =
            unique_selector(&picked.document, &picked.path).unwrap_or_else(|| "body".into());
        let screenshot = pick_screenshot_path();
        let screenshot_id = screenshot.clone();
        let resolved = picked
            .source
            .as_ref()
            .map(|reported| resolve_source(reported, &self.project_folders(cx)));
        let candidates = resolved
            .as_ref()
            .map(|resolved| resolved.candidates.clone())
            .unwrap_or_default();
        let source = resolved.map(|resolved| resolved.source);
        let draft = PageComment {
            selector,
            text: short_text(&picked.text, 20),
            html: truncate_html(&picked.html),
            styles: picked.styles.clone(),
            screenshot: Some(screenshot.clone()),
            source,
            comment: String::new(),
        };
        if let Some(host) = &self.host {
            capture_element(host, &picked, screenshot);
        }
        let anchor = gpui::point(
            px(picked.rect.x as f32),
            px((picked.rect.y + picked.rect.height) as f32),
        );
        self.open_popup(None, draft, anchor, window, cx);
        self.find_source_file(screenshot_id, candidates, cx);
    }

    /// Finds which of the files a source may be exists, without blocking the
    /// UI, and makes the comment's source row openable. A remote project's
    /// files aren't on this computer: its sources are only shown.
    fn find_source_file(
        &self,
        comment: std::path::PathBuf,
        candidates: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let (fs, local) =
            project.read_with(cx, |project, _| (project.fs().clone(), project.is_local()));
        if !local || candidates.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            for candidate in candidates {
                if !fs.is_file(&candidate).await {
                    continue;
                }
                this.update(cx, |this, cx| {
                    let sources = this
                        .popup
                        .iter_mut()
                        .map(|popup| &mut popup.draft)
                        .chain(this.comments.iter_mut())
                        .filter(|in_view| in_view.screenshot.as_deref() == Some(comment.as_path()))
                        .filter_map(|in_view| in_view.source.as_mut());
                    for source in sources {
                        source.abs_path = Some(candidate.clone());
                    }
                    cx.notify();
                })
                .log_err();
                break;
            }
        })
        .detach();
    }

    fn project_folders(&self, cx: &App) -> Vec<std::path::PathBuf> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };
        workspace
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    /// Opens the source file of a comment at its line.
    fn open_source(&mut self, source: &PageSource, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(abs_path), Some(workspace)) = (source.abs_path.clone(), self.workspace.upgrade())
        else {
            return;
        };
        let opening = workspace.update(cx, |workspace, cx| {
            workspace.open_abs_path(
                abs_path,
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let point = source.line.map(|line| {
            language::Point::new(
                line.saturating_sub(1),
                source.column.unwrap_or(1).saturating_sub(1),
            )
        });
        cx.spawn_in(window, async move |_, cx| {
            let item = opening.await?;
            if let Some(point) = point {
                cx.update(|window, cx| {
                    if let Some(editor) = item.act_as::<Editor>(cx) {
                        editor.update(cx, |editor, cx| {
                            editor.go_to_singleton_buffer_point(point, window, cx)
                        });
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn render_source_row(&self, source: PageSource, cx: &mut Context<Self>) -> AnyElement {
        let openable = source.abs_path.is_some();
        let color = if openable {
            Color::Accent
        } else {
            Color::Muted
        };
        h_flex()
            .id("browser-comment-source")
            .gap_1p5()
            .min_w_0()
            .child(
                Icon::new(IconName::FileCode)
                    .size(IconSize::XSmall)
                    .color(color),
            )
            // The line number stays when a long path is cut.
            .child(
                div().min_w_0().child(
                    Label::new(source.file.clone())
                        .size(LabelSize::Small)
                        .color(color)
                        .buffer_font(cx)
                        .truncate(),
                ),
            )
            .when_some(source.line, |this, line| {
                this.child(
                    Label::new(format!(":{line}"))
                        .size(LabelSize::Small)
                        .color(color)
                        .buffer_font(cx)
                        .flex_none(),
                )
            })
            .when_some(source.component.clone(), |this, component| {
                this.child(
                    div().max_w(px(100.)).flex_none().child(
                        Label::new(format!("· {component}"))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
                )
            })
            .when(openable, |this| {
                this.cursor_pointer()
                    .tooltip(Tooltip::text(tr("Open in editor", "在编辑器中打开")))
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.open_source(&source, window, cx)
                        }),
                    )
            })
            .into_any_element()
    }

    fn open_popup(
        &mut self,
        index: Option<usize>,
        draft: PageComment,
        anchor: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(2, 8, window, cx);
            editor.set_placeholder_text(tr("What should change?", "要改什么？"), window, cx);
            editor.set_text(draft.comment.clone(), window, cx);
            editor
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.popup = Some(CommentPopup {
            index,
            draft,
            editor,
            anchor,
        });
        cx.notify();
    }

    fn close_popup(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        let text = popup.editor.read(cx).text(cx).trim().to_string();
        let mut draft = popup.draft;
        match (save, popup.index) {
            (true, _) if text.is_empty() => {}
            (true, Some(index)) => {
                draft.comment = text;
                if let Some(comment) = self.comments.get_mut(index) {
                    *comment = draft;
                }
            }
            (true, None) => {
                draft.comment = text;
                self.comments.push(draft);
            }
            (false, None) => {
                if let Some(path) = &draft.screenshot {
                    std::fs::remove_file(path).ok();
                }
            }
            (false, Some(_)) => {}
        }
        self.update_marks();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn delete_popup_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        if let Some(index) = popup.index
            && index < self.comments.len()
        {
            let removed = self.comments.remove(index);
            if let Some(path) = &removed.screenshot {
                std::fs::remove_file(path).ok();
            }
        }
        self.update_marks();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn send_comments(
        &mut self,
        _: &SendCommentsToAgent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send(false, window, cx);
    }

    /// Pastes the comments into an agent's prompt (without sending it) and
    /// clears them.
    fn send(&mut self, choose_terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.comments.is_empty() {
            return;
        }
        let mut comments = std::mem::take(&mut self.comments);
        for comment in &mut comments {
            if comment
                .screenshot
                .as_ref()
                .is_some_and(|path| !path.is_file())
            {
                comment.screenshot = None;
            }
        }
        window.dispatch_action(
            Box::new(SendPageCommentsToAgent {
                url: self.url.clone(),
                comments,
                choose_terminal,
                issues: self.issues_to_send(),
            }),
            cx,
        );
        self.set_picking(false, cx);
        self.update_marks();
        cx.notify();
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.suggestions.is_empty() {
            return None;
        }
        let bounds = self.address_bounds.get()?;
        let colors = cx.theme().colors();
        let rows = self
            .suggestions
            .iter()
            .enumerate()
            .map(|(index, suggestion)| {
                let selected = self.selected_suggestion == Some(index);
                let open_tab = match suggestion.source {
                    SuggestionSource::OpenTab(position) => self
                        .suggestion_tabs
                        .get(position)
                        .and_then(|tab| tab.upgrade()),
                    SuggestionSource::History => None,
                };
                let icon = match open_tab
                    .as_ref()
                    .and_then(|tab| tab.read(cx).favicon.clone())
                {
                    Some(image) => favicon_image(image),
                    None => Icon::new(IconName::ToolWeb)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .into_any_element(),
                };
                h_flex()
                    .id(("browser-suggestion", index))
                    .debug_selector(|| format!("browser-suggestion-{index}"))
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .rounded_sm()
                    .when(selected, |row| row.bg(colors.ghost_element_selected))
                    .hover(|row| row.bg(colors.ghost_element_hover))
                    // The press, not the click: the address bar loses focus on a
                    // click, which closes this list.
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.choose_suggestion(index, window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(icon)
                    .child(
                        Label::new(display_address(&suggestion.url))
                            .size(LabelSize::Small)
                            .buffer_font(cx)
                            .single_line(),
                    )
                    .when(!suggestion.title.is_empty(), |row| {
                        row.child(
                            div().min_w_0().overflow_hidden().child(
                                Label::new(suggestion.title.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .single_line()
                                    .truncate(),
                            ),
                        )
                    })
                    .when(open_tab.is_some(), |row| {
                        row.child(
                            div().flex_none().ml_auto().child(
                                Label::new(tr("Open", "已打开"))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                        )
                    })
            });
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(bounds.origin + gpui::point(px(0.), bounds.size.height + px(2.)))
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        v_flex()
                            .id("browser-suggestions")
                            .occlude()
                            .w(bounds.size.width.max(px(320.)))
                            .p_1()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.elevated_surface_background)
                            .shadow_lg()
                            .children(rows),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    fn render_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let popup = self.popup.as_ref()?;
        let origin = self.surface_bounds.get()?.origin;
        let position = origin + popup.anchor + gpui::point(px(0.), px(6.));
        let title = if popup.draft.text.is_empty() {
            popup.draft.selector.clone()
        } else {
            format!("{} “{}”", popup.draft.selector, popup.draft.text)
        };
        let editing = popup.index.is_some();
        let source_row = popup
            .draft
            .source
            .clone()
            .map(|source| self.render_source_row(source, cx));
        let colors = cx.theme().colors();
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(position)
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        v_flex()
                            .id("browser-comment-popup")
                            .occlude()
                            .w(px(300.))
                            .p_3()
                            .gap_2()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.elevated_surface_background)
                            .shadow_lg()
                            .key_context("BrowserCommentPopup")
                            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                                this.close_popup(false, window, cx)
                            }))
                            .on_action(cx.listener(
                                |this, _: &editor::actions::Cancel, window, cx| {
                                    this.close_popup(false, window, cx)
                                },
                            ))
                            .child(
                                Label::new(title)
                                    .size(LabelSize::Small)
                                    .color(Color::Accent)
                                    .buffer_font(cx)
                                    .truncate(),
                            )
                            .children(source_row)
                            .child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(colors.border_focused)
                                    .bg(colors.editor_background)
                                    .child(popup.editor.clone()),
                            )
                            .child(
                                h_flex()
                                    .justify_end()
                                    .gap_2()
                                    .when(editing, |this| {
                                        this.child(
                                            Button::new("comment-delete", tr("Delete", "删除"))
                                                .style(ButtonStyle::Subtle)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.delete_popup_comment(window, cx)
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("comment-cancel", tr("Cancel", "取消"))
                                            .style(ButtonStyle::Outlined)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_popup(false, window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new(
                                            "comment-add",
                                            if editing {
                                                tr("Save", "保存")
                                            } else {
                                                tr("Add", "添加")
                                            },
                                        )
                                        .style(ButtonStyle::Filled)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.close_popup(true, window, cx)
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    fn render_unavailable(
        &self,
        runtime_missing: bool,
        error: &str,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let url = self.url.clone();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Label::new(if runtime_missing {
                SharedString::from(tr(
                    "Microsoft Edge WebView2 Runtime is required",
                    "需要安装 Microsoft Edge WebView2 运行时",
                ))
            } else {
                SharedString::from(format!(
                    "{} {error}",
                    tr("The page could not be shown:", "无法显示网页：")
                ))
            }))
            .child(
                h_flex()
                    .gap_2()
                    .when(runtime_missing, |this| {
                        this.child(
                            Button::new("download-webview2", tr("Download", "下载"))
                                .style(ButtonStyle::Filled)
                                .on_click(|_, _, cx| {
                                    cx.open_url(
                                        "https://developer.microsoft.com/microsoft-edge/webview2/",
                                    )
                                }),
                        )
                    })
                    .when(!url.is_empty(), |this| {
                        this.child(
                            Button::new(
                                "open-in-system-browser",
                                tr("Open in System Browser", "在系统浏览器中打开"),
                            )
                            .style(ButtonStyle::Outlined)
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    }),
            )
            .into_any_element()
    }
}

/// How long a screenshot may take before Solo gives up on the page.
const CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Hides or shows what Pick put in the page.
fn set_pick_hidden(host: &Host, hidden: bool) {
    host.execute_script(
        &format!("window.__soloPick && window.__soloPick.setHidden({hidden})"),
        Box::new(|_| {}),
    );
}

/// Element screenshots go to `<data dir>/browser/picks`; ones older than a
/// week are deleted when Solo starts (see [`crate::clean_up_old_images`]).
pub(crate) fn picks_dir() -> std::path::PathBuf {
    paths::data_dir().join("browser").join("picks")
}

fn pick_screenshot_path() -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    picks_dir().join(format!("{stamp}.png"))
}

/// The largest icon kept, in pixels along each side. Icons are drawn at 16.
const MAX_FAVICON_SIDE: u32 = 256;

/// The icon in `png`, or `None` when it is not a PNG, or too large to be an icon.
fn favicon_image_from(png: &[u8]) -> Option<Arc<Image>> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    let header = png.get(..24)?;
    if !header.starts_with(SIGNATURE) || &header[12..16] != b"IHDR" {
        return None;
    }
    let side = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let (width, height) = (side(&header[16..20]), side(&header[20..24]));
    ((1..=MAX_FAVICON_SIDE).contains(&width) && (1..=MAX_FAVICON_SIDE).contains(&height))
        .then(|| Arc::new(Image::from_bytes(ImageFormat::Png, png.to_vec())))
}

/// The browser tabs that are open, for what concerns all of them.
#[derive(Default)]
struct OpenBrowserTabs(Vec<WeakEntity<BrowserView>>);

impl gpui::Global for OpenBrowserTabs {}

fn register_tab(tab: WeakEntity<BrowserView>, cx: &mut App) {
    let tabs = cx.default_global::<OpenBrowserTabs>();
    tabs.0.retain(|known| known.upgrade().is_some());
    tabs.0.push(tab);
}

/// Forgets the pages visited: in memory, in the database and in the web
/// view, and takes them out of the lists the address bars show now.
pub(crate) fn clear_browsing_history(cx: &mut App) {
    use workspace::notifications::{
        NotificationId, show_app_notification, simple_message_notification::MessageNotification,
    };
    let db = BrowserDb::global(cx);
    BrowsingHistory::ensure_global(cx);
    cx.update_global::<BrowsingHistory, _>(|history, cx| history.clear(&db, cx));
    let tabs: Vec<_> = cx
        .default_global::<OpenBrowserTabs>()
        .0
        .iter()
        .filter_map(|tab| tab.upgrade())
        .collect();
    // Each profile keeps its own history in the web view: clear it once in
    // each, through any tab that uses it.
    let mut profiles_cleared: Vec<Profile> = Vec::new();
    for tab in tabs {
        tab.update(cx, |tab, cx| {
            if !profiles_cleared.contains(&tab.profile) && tab.clear_web_view_history() {
                profiles_cleared.push(tab.profile);
            }
            tab.suggestions
                .retain(|suggestion| suggestion.source != SuggestionSource::History);
            tab.selected_suggestion = None;
            cx.notify();
        });
    }
    struct ClearedNotification;
    show_app_notification(NotificationId::unique::<ClearedNotification>(), cx, |cx| {
        cx.new(|cx| {
            MessageNotification::new(tr("Browsing history cleared", "浏览历史已清除"), cx)
                .show_suppress_button(false)
        })
    });
}

/// The widest a page's title is drawn in the tab bar. In rems, so that a
/// larger UI font shows as much of the title.
const TAB_TITLE_MAX_WIDTH: Rems = rems(12.5);

const TAB_TITLE_SELECTOR: &str = "browser-tab-title";
const TAB_TITLE_END_SELECTOR: &str = "browser-tab-title-end";

/// What a browser tab's tooltip shows: the address, under the whole title
/// when the tab cuts it.
#[derive(Debug, PartialEq)]
struct TabTooltip {
    title: Option<SharedString>,
    url: SharedString,
}

impl BrowserView {
    /// What the tooltip shows when it is shown, measured then: `None` for a
    /// tab without an address, which has no tooltip.
    fn tab_tooltip(&self, cx: &App) -> Option<impl Fn(&Window, &App) -> TabTooltip + 'static> {
        let url = self.tab_tooltip_text(cx)?;
        let title: Option<SharedString> = self.title.clone().map(Into::into);
        Some(move |window: &Window, cx: &App| TabTooltip {
            title: cut_tab_title(title.as_ref(), window, cx),
            url: url.clone(),
        })
    }
}

/// The page's title if the tab bar cuts it, measured with the font and size
/// its label is drawn with. A tab that shows the address has no title here.
fn cut_tab_title(title: Option<&SharedString>, window: &Window, cx: &App) -> Option<SharedString> {
    let title = title?;
    (tab_title_width(title, window, cx) > TAB_TITLE_MAX_WIDTH.to_pixels(window.rem_size()))
        .then(|| title.clone())
}

/// How wide `title` is in a tab's label, which shows line breaks and tabs as
/// symbols (and text to shape can't have line breaks).
fn tab_title_width(title: &SharedString, window: &Window, cx: &App) -> Pixels {
    let title: SharedString = match ui::utils::replace_control_characters(title) {
        Cow::Owned(shown) => shown.into(),
        Cow::Borrowed(_) => title.clone(),
    };
    let run = TextRun {
        len: title.len(),
        font: theme::theme_settings(cx).ui_font(cx).clone(),
        ..Default::default()
    };
    window
        .text_system()
        .shape_line(
            title,
            TextSize::Default.rems(cx).to_pixels(window.rem_size()),
            &[run],
            None,
        )
        .width
}

/// A page's icon at the size of a tab's icon.
fn favicon_image(image: Arc<Image>) -> AnyElement {
    img(image)
        .size(px(16.))
        .flex_none()
        .object_fit(ObjectFit::Contain)
        .into_any_element()
}

/// The list of a page's errors that the red count opens.
struct PageIssuesPopover {
    view: WeakEntity<BrowserView>,
    focus_handle: FocusHandle,
    /// Errors that arrive while the list is open show up in it.
    _observe_view: Option<Subscription>,
}

impl PageIssuesPopover {
    fn new(view: WeakEntity<BrowserView>, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let observe_view = view
            .upgrade()
            .map(|view| cx.observe(&view, |_, _, cx| cx.notify()));
        Self {
            view,
            focus_handle: cx.focus_handle(),
            _observe_view: observe_view,
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| {
                view.page_log.clear();
                cx.notify();
            })
            .ok();
        cx.emit(DismissEvent);
    }

    fn send(&mut self, choose_terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.send_issues(choose_terminal, window, cx))
            .ok();
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for PageIssuesPopover {}

impl Focusable for PageIssuesPopover {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PageIssuesPopover {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let rows: Vec<_> = self
            .view
            .upgrade()
            .map(|view| view.read(cx).page_log.issues().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        v_flex()
            .id("browser-issues-popover")
            .track_focus(&self.focus_handle)
            .key_context("BrowserIssues")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .occlude()
            .w(px(440.))
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .shadow_lg()
            .child(
                div().px_3().pt_1().pb_1p5().child(
                    Label::new(tr("Page errors", "页面报错"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
            )
            .child(
                v_flex()
                    .id("browser-issues-list")
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .children(rows.into_iter().enumerate().map(|(index, row)| {
                        let (text, detail) = issue_texts(&row);
                        h_flex()
                            .id(("browser-issue", index))
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_start()
                            .child(
                                Icon::new(IconName::XCircle)
                                    .size(IconSize::Small)
                                    .color(Color::Error),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Label::new(text).size(LabelSize::Small).buffer_font(cx))
                                    .child(
                                        Label::new(detail)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted)
                                            .buffer_font(cx),
                                    ),
                            )
                    })),
            )
            .child(div().h(px(1.)).my_1().bg(colors.border_variant))
            .child(
                h_flex()
                    .px_2p5()
                    .pt_1()
                    .pb_1p5()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("browser-issues-clear", tr("Clear", "清空"))
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                    )
                    .child(
                        h_flex()
                            .child(
                                Button::new(
                                    "browser-issues-send",
                                    tr("Send to Agent", "发给 agent"),
                                )
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.send(false, window, cx)),
                                ),
                            )
                            .child(
                                IconButton::new(
                                    "browser-issues-send-choose",
                                    IconName::ChevronDown,
                                )
                                .icon_size(IconSize::Small)
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .tooltip(Tooltip::text(tr("Choose an agent…", "选择 agent…")))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.send(true, window, cx)),
                                ),
                            ),
                    ),
            )
    }
}

/// The two lines of a list entry: what happened, and where and when.
fn issue_texts(logged: &page_log::LoggedIssue) -> (SharedString, SharedString) {
    use solo_actions::agent_terminal::PageIssue;
    match &logged.issue {
        PageIssue::Console { message, location } => (
            message.clone().into(),
            match location {
                Some(location) => format!("{location} · {}", logged.time),
                None => logged.time.clone(),
            }
            .into(),
        ),
        PageIssue::Request {
            method,
            path,
            status,
        } => (
            format!("{method} {path}  {status}").into(),
            match logged.duration_ms {
                Some(duration) => format!("{duration} ms · {}", logged.time),
                None => logged.time.clone(),
            }
            .into(),
        ),
    }
}

/// The bottom-left corner of a `{x, y, width, height}` box from the page.
fn rect_anchor(rect: &serde_json::Value) -> gpui::Point<Pixels> {
    let number = |key: &str| rect[key].as_f64().unwrap_or(0.) as f32;
    gpui::point(px(number("x")), px(number("y") + number("height")))
}

/// Saves a screenshot of the picked element to `path`, in the background of
/// the page's own process.
fn capture_element(host: &Host, picked: &PickedElement, path: std::path::PathBuf) {
    let rect = picked.rect;
    let params = serde_json::json!({
        "format": "png",
        "clip": {
            // Document coordinates.
            "x": rect.x + picked.scroll_x,
            "y": rect.y + picked.scroll_y,
            "width": rect.width.max(1.),
            "height": rect.height.max(1.),
            "scale": 1,
        },
    });
    host.call_devtools(
        "Page.captureScreenshot",
        &params.to_string(),
        Box::new(move |result| {
            use base64::Engine as _;
            let written = result.and_then(|json| {
                let value: serde_json::Value = serde_json::from_str(&json)?;
                let data = value["data"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("no image data"))?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&path, bytes)?;
                Ok(())
            });
            if let Err(error) = written {
                log::warn!("element screenshot: {error:#}");
            }
        }),
    );
}

/// The browser process's settings: where it keeps its data, and the debugging
/// port when agents may control it.
pub(crate) fn environment_config(cx: &App) -> EnvironmentConfig {
    EnvironmentConfig {
        user_data_dir: paths::data_dir().join("browser"),
        remote_debugging_port: crate::agent_control::debugging_port(cx),
    }
}

impl EventEmitter<BrowserEvent> for BrowserView {}

impl Focusable for BrowserView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BrowserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyElement = match &self.state {
            HostState::Unavailable {
                runtime_missing,
                error,
            } => {
                let (runtime_missing, error) = (*runtime_missing, error.clone());
                self.render_unavailable(runtime_missing, &error, cx)
            }
            HostState::Starting | HostState::Ready => {
                let surface = WebSurface {
                    view: cx.entity().downgrade(),
                    hitbox: self.surface_hitbox.clone(),
                    bounds: self.surface_bounds.clone(),
                };
                match self.viewport.size() {
                    None => div().size_full().child(surface).into_any_element(),
                    Some((width, height)) => v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .bg(cx.theme().colors().panel_background)
                        .child(
                            div()
                                .w(px(width))
                                .h(px(height))
                                .max_w_full()
                                .max_h(gpui::relative(0.92))
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .child(surface),
                        )
                        .child(
                            Label::new(format!("{} × {}", width as u32, height as u32))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .into_any_element(),
                }
            }
        };

        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .key_context("BrowserView")
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::reload))
            .on_action(cx.listener(Self::hard_reload))
            .on_action(cx.listener(Self::focus_address_bar))
            .on_action(cx.listener(Self::open_devtools))
            .on_action(cx.listener(Self::find_in_page))
            .on_action(cx.listener(Self::open_in_system_browser))
            .on_action(cx.listener(Self::copy_url))
            .on_action(cx.listener(Self::toggle_pick))
            .on_action(cx.listener(Self::send_comments))
            .on_action(cx.listener(Self::capture_visible))
            .on_action(cx.listener(Self::capture_full_page))
            .on_action(cx.listener(Self::capture_region))
            .on_action(cx.listener(Self::toggle_agent_sharing))
            .bg(cx.theme().colors().editor_background)
            .child(self.render_toolbar(cx))
            .when_some(self.render_agent_banner(cx), |this, banner| this.child(banner))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(content)
                    .when_some(self.shot.as_ref(), |this, shot| {
                        // Over the page, which Solo cuts out of its window
                        // wherever something is drawn on top of it.
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .occlude()
                                .child(shot.editor.clone()),
                        )
                    }),
            )
            .when_some(self.render_popup(cx), |this, popup| this.child(popup))
            .when_some(self.render_suggestions(cx), |this, list| this.child(list))
            .when_some(self.render_permission_card(window, cx), |this, card| {
                this.child(card)
            })
    }
}

/// The area the page covers. Paints nothing: the page's window sits on top.
struct WebSurface {
    view: WeakEntity<BrowserView>,
    hitbox: Rc<Cell<Option<HitboxId>>>,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl IntoElement for WebSurface {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for WebSurface {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = gpui::Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = gpui::relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        self.hitbox.set(Some(hitbox.id));
        self.bounds.set(Some(bounds));
        hitbox
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let size = (
            f32::from(bounds.size.width).round() as i32,
            f32::from(bounds.size.height).round() as i32,
        );
        if let Some(view) = self.view.upgrade() {
            // Changing the emulated size does not change Solo's layout, so it
            // can happen while painting.
            let view = view.downgrade();
            window.defer(cx, move |_, cx| {
                view.update(cx, |view, _| view.apply_viewport(size)).ok();
            });
        }
    }
}

impl Item for BrowserView {
    type Event = BrowserEvent;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        match &self.title {
            Some(title) => title.clone().into(),
            None if !self.url.is_empty() => display_address(&self.url).into(),
            None => tr("New Tab", "新标签页").into(),
        }
    }

    /// The globe, until the page tells its own icon, which [`Self::tab_content`]
    /// draws (the tab's icon is a vector icon).
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        self.favicon.is_none().then(|| Icon::new(IconName::ToolWeb))
    }

    fn tab_icon_badge(&self, _: &App) -> Option<Icon> {
        self.agent_badge()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        (!self.url.is_empty()).then(|| self.url.clone().into())
    }

    /// The address, under the whole title when the tab cuts it.
    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        let tooltip = self.tab_tooltip(cx)?;
        Some(TabTooltipContent::Custom(Box::new(
            move |window, cx| match tooltip(window, cx) {
                TabTooltip {
                    title: Some(title),
                    url,
                } => Tooltip::with_meta(title, None, url, cx),
                TabTooltip { title: None, url } => Tooltip::simple(url, cx),
            },
        )))
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            BrowserEvent::TitleChanged | BrowserEvent::IconChanged => f(ItemEvent::UpdateTab),
        }
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        let label = Label::new(self.tab_content_text(0, cx))
            .single_line()
            // The page's own words: one that is also a word of Solo's
            // interface ("Settings") is not translated.
            .untranslated()
            .color(params.text_color());
        // SOLO: a page's title can be a whole sentence; in the tab bar it is
        // cut so the other tabs keep their room. The tab switcher asks for
        // the whole title.
        let label = if params.max_title_len.is_none() {
            h_flex()
                .debug_selector(|| TAB_TITLE_SELECTOR.into())
                .min_w_0()
                .max_w(TAB_TITLE_MAX_WIDTH)
                .child(label.truncate())
                // Where the label ends, which only tests look at: a label
                // that isn't cut runs past the title's room.
                .when(cfg!(test), |this| {
                    this.child(
                        div()
                            .debug_selector(|| TAB_TITLE_END_SELECTOR.into())
                            .flex_none(),
                    )
                })
                .into_any_element()
        } else {
            label.into_any_element()
        };
        let Some(image) = &self.favicon else {
            return label;
        };
        let icon = match self.agent_badge() {
            // The pane puts an agent's logo on the tab's vector icon, which a
            // tab with the page's own icon doesn't show: it goes on that one.
            Some(badge) => {
                let knockout = if params.selected {
                    cx.theme().colors().tab_active_background
                } else {
                    cx.theme().colors().tab_bar_background
                };
                div()
                    .relative()
                    .flex_none()
                    .child(favicon_image(image.clone()))
                    .child(
                        div()
                            .absolute()
                            .right(px(-5.))
                            .bottom(px(-4.))
                            .size(px(11.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(knockout)
                            .child(badge.size(IconSize::Indicator)),
                    )
                    .into_any_element()
            }
            None => favicon_image(image.clone()),
        };
        h_flex().gap_1().child(icon).child(label).into_any_element()
    }

    fn include_in_nav_history() -> bool {
        false
    }

    fn on_removed(&self, cx: &mut Context<Self>) {
        self.check_closed_for_agents(cx);
    }
}

impl SerializableItem for BrowserView {
    fn serialized_item_kind() -> &'static str {
        "BrowserView"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = BrowserDb::global(cx);
        workspace::delete_unloaded_items(alive_items, workspace_id, "browser_tabs", &db, cx)
    }

    fn deserialize(
        _project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        let db = BrowserDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (url, agent_profile) = match db.get_tab(item_id, workspace_id)? {
                Some((url, agent_profile)) => (restored_address(Some(url)), agent_profile),
                None => (None, false),
            };
            let profile = if agent_profile {
                Profile::Agent
            } else {
                Profile::User
            };
            cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut view =
                        BrowserView::restored(url.clone(), profile, workspace, window, cx);
                    // Coming back at start is not a visit.
                    view.counted_url = url;
                    view
                })
            })
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let url = self.url.clone();
        let agent_profile = self.profile == Profile::Agent;
        let db = BrowserDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_tab(item_id, workspace_id, url, agent_profile).await
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        matches!(event, BrowserEvent::TitleChanged)
    }
}

/// An empty tab is saved with an empty address, and navigating to that fails:
/// it comes back as an empty tab again.
fn restored_address(saved: Option<String>) -> Option<String> {
    saved.filter(|url| !url.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::MAX_HISTORY_ROWS;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use serde_json::json;
    use settings::SettingsStore;
    use solo_actions::{agent_terminal::PageIssue, browser::ClearBrowsingHistory};
    use std::{cell::RefCell, rc::Rc};

    /// 1x1 transparent PNG.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    fn pick_message(source: &str, seq: u64) -> String {
        format!(
            r#"{{"type":"pick","seq":{seq},"path":[1,0],"text":"Buy milk","html":"<li>Buy milk</li>","styles":[],"rect":{{"x":10,"y":20,"width":100,"height":30}},"document":{{"t":"html","k":[{{"t":"head"}},{{"t":"body","k":[{{"t":"li"}}]}}]}}{source}}}"#
        )
    }

    fn source_of(file: &str) -> String {
        let file = serde_json::Value::from(file);
        format!(r#","source":{{"file":{file},"line":24,"column":7,"component":"TodoItem"}}"#)
    }

    /// A project with a source file, and a file outside it that a page must
    /// not be able to open.
    async fn browser_in_project(
        cx: &mut TestAppContext,
    ) -> (
        Entity<BrowserView>,
        Entity<Workspace>,
        &mut VisualTestContext,
    ) {
        init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        let lines = (1..=40)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        fs.insert_tree(
            "/proj",
            serde_json::json!({ "src": { "components": { "TodoItem.tsx": lines } } }),
        )
        .await;
        fs.insert_tree("/outside", serde_json::json!({ "secret.tsx": "secret\n" }))
            .await;
        let project = Project::test(fs, ["/proj".as_ref()], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let view = cx.new(|cx| BrowserView::new(None, workspace.weak_handle(), window, cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        cx.run_until_parked();
        (view, workspace, cx)
    }

    fn pick(view: &Entity<BrowserView>, message: &str, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.handle_pick_message(message, window, cx)
        });
        cx.run_until_parked();
    }

    fn draft_source(view: &Entity<BrowserView>, cx: &mut VisualTestContext) -> Option<PageSource> {
        view.read_with(cx, |view, _| {
            view.popup
                .as_ref()
                .expect("the comment box is open")
                .draft
                .source
                .clone()
        })
    }

    fn start_picking(view: &Entity<BrowserView>, cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| view.set_picking(true, cx));
    }

    fn active_editor_path(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Option<(String, u32)> {
        workspace.update_in(cx, |workspace, _, cx| {
            let editor = workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<Editor>(cx))?;
            let path = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .and_then(|buffer| buffer.read(cx).file().map(|file| file.path().clone()))?;
            let row = editor.update(cx, |editor, cx| {
                editor
                    .selections
                    .newest::<language::Point>(&editor.display_snapshot(cx))
                    .head()
                    .row
            });
            Some((path.as_unix_str().to_string(), row))
        })
    }

    /// Picking an element of a development page shows where it is in the
    /// project's source, and clicking the row opens that line. A page that
    /// says nothing, or says it badly, is picked like before.
    #[gpui::test]
    async fn test_picked_element_shows_its_source_and_opens_it(cx: &mut TestAppContext) {
        let (view, workspace, cx) = browser_in_project(cx).await;
        start_picking(&view, cx);
        pick(
            &view,
            &pick_message(&source_of("/proj/src/components/TodoItem.tsx"), 1),
            cx,
        );
        let source = draft_source(&view, cx).expect("the comment box has the source");
        assert_eq!(source.location(), "src/components/TodoItem.tsx:24");
        assert_eq!(source.component.as_deref(), Some("TodoItem"));
        assert!(
            source.abs_path.is_some(),
            "the file was found in the project"
        );

        view.update_in(cx, |view, window, cx| view.open_source(&source, window, cx));
        cx.run_until_parked();
        assert_eq!(
            active_editor_path(&workspace, cx),
            Some(("src/components/TodoItem.tsx".to_string(), 23)),
            "line 24 is row 23"
        );

        for (second, seq) in [
            ("", 2),
            (r#","source":{"file":7}"#, 3),
            (r#","source":{"file":"src/nowhere.tsx","line":"x"}"#, 4),
        ] {
            pick(&view, &pick_message(second, seq), cx);
            assert_eq!(draft_source(&view, cx), None);
        }
    }

    /// A page names any file it likes: only files of the project open, and
    /// the others are shown, not linked.
    #[gpui::test]
    async fn test_a_page_cannot_make_the_row_open_files_outside_the_project(
        cx: &mut TestAppContext,
    ) {
        let (view, workspace, cx) = browser_in_project(cx).await;
        start_picking(&view, cx);
        let before = active_editor_path(&workspace, cx);
        for (seq, file) in [
            "/proj/../outside/secret.tsx",
            "/outside/secret.tsx",
            "../outside/secret.tsx",
            "src/../../outside/secret.tsx",
            "http://localhost:5173/@fs//outside/secret.tsx",
            "//server/share/secret.tsx",
            r"\\server\share\secret.tsx",
            r"\\?\C:\Windows\win.ini",
            "file://server/share/secret.tsx",
            "/src/missing.tsx",
        ]
        .into_iter()
        .enumerate()
        {
            pick(&view, &pick_message(&source_of(file), seq as u64 + 1), cx);
            let source = draft_source(&view, cx).expect("the source is shown");
            assert_eq!(source.abs_path, None, "{file} is only shown");
            view.update_in(cx, |view, window, cx| view.open_source(&source, window, cx));
            cx.run_until_parked();
            assert_eq!(active_editor_path(&workspace, cx), before, "{file}");
        }
    }

    /// A page that was navigated to counts its clicks from 1 again; its first
    /// click must not look like an old one of the page before.
    #[gpui::test]
    async fn test_clicks_after_a_navigation_are_taken(cx: &mut TestAppContext) {
        let (view, _, cx) = browser_in_project(cx).await;
        start_picking(&view, cx);
        for seq in 1..=3 {
            pick(
                &view,
                &pick_message(&source_of("/proj/src/other.tsx"), seq),
                cx,
            );
        }
        view.update_in(cx, |view, window, cx| {
            view.handle_host_event(HostEvent::Loading(true), window, cx);
            view.handle_host_event(HostEvent::Loading(false), window, cx);
        });
        pick(
            &view,
            &pick_message(&source_of("/proj/src/components/TodoItem.tsx"), 1),
            cx,
        );
        assert_eq!(
            draft_source(&view, cx).map(|source| source.file),
            Some("src/components/TodoItem.tsx".to_string()),
            "the first click of the new page is taken"
        );
    }

    /// The page can post a pick at any time, and a click that was still
    /// looking up its source can arrive after Pick was turned off.
    #[gpui::test]
    async fn test_picks_are_only_taken_while_picking(cx: &mut TestAppContext) {
        let (view, _, cx) = browser_in_project(cx).await;
        let message = pick_message(&source_of("/proj/src/components/TodoItem.tsx"), 1);
        pick(&view, &message, cx);
        assert!(
            view.read_with(cx, |view, _| view.popup.is_none()),
            "not picking: the message is dropped"
        );
        start_picking(&view, cx);
        view.update(cx, |view, cx| view.set_picking(false, cx));
        pick(&view, &message, cx);
        assert!(
            view.read_with(cx, |view, _| view.popup.is_none()),
            "Pick was turned off before the result came"
        );
    }

    /// Two clicks in a row: the lookups may finish in either order, and the
    /// comment box is for the last click.
    #[gpui::test]
    async fn test_an_old_click_does_not_replace_the_last_one(cx: &mut TestAppContext) {
        let (view, _, cx) = browser_in_project(cx).await;
        start_picking(&view, cx);
        pick(
            &view,
            &pick_message(&source_of("/proj/src/components/TodoItem.tsx"), 2),
            cx,
        );
        pick(
            &view,
            &pick_message(&source_of("/proj/src/other.tsx"), 1),
            cx,
        );
        assert_eq!(
            draft_source(&view, cx).map(|source| source.file),
            Some("src/components/TodoItem.tsx".to_string())
        );
        // Picking again starts counting again.
        view.update(cx, |view, cx| view.set_picking(false, cx));
        start_picking(&view, cx);
        pick(
            &view,
            &pick_message(&source_of("/proj/src/other.tsx"), 1),
            cx,
        );
        assert_eq!(
            draft_source(&view, cx).map(|source| source.file),
            Some("src/other.tsx".to_string())
        );
    }

    /// A window with a workspace and one browser tab for each of `urls`.
    async fn open_tabs<'a>(
        urls: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Vec<Entity<BrowserView>>, &'a mut VisualTestContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let views = urls
            .iter()
            .map(|url| {
                workspace.update_in(cx, |workspace, window, cx| {
                    let weak = cx.entity().downgrade();
                    let url = (!url.is_empty()).then(|| url.to_string());
                    let view = cx.new(|cx| BrowserView::new(url, weak, window, cx));
                    workspace.add_item_to_active_pane(
                        Box::new(view.clone()),
                        None,
                        true,
                        window,
                        cx,
                    );
                    view
                })
            })
            .collect();
        (views, cx)
    }

    fn host_event(view: &Entity<BrowserView>, event: HostEvent, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.handle_host_event(event, window, cx)
        });
    }

    /// Draws twice: the list is placed by where the address bar was last drawn.
    fn draw(cx: &mut VisualTestContext) {
        for _ in 0..2 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    /// The address bar has the focus and `text` is typed into it.
    fn typed(view: &Entity<BrowserView>, text: &str, cx: &mut VisualTestContext) {
        // Only the tab that is shown is drawn.
        let workspace = view.read_with(cx, |view, _| view.workspace.upgrade().expect("open"));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(view, true, true, window, cx)
        });
        view.update_in(cx, |view, window, cx| {
            window.focus(&view.address_editor.focus_handle(cx), cx);
            view.address_editor
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
        });
        cx.run_until_parked();
        draw(cx);
    }

    fn suggested(view: &Entity<BrowserView>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |view, _| {
            view.suggestions
                .iter()
                .map(|suggestion| suggestion.url.clone())
                .collect()
        })
    }

    fn selected(view: &Entity<BrowserView>, cx: &mut VisualTestContext) -> Option<usize> {
        view.read_with(cx, |view, _| view.selected_suggestion)
    }

    /// A visit the way a page that finished loading records it.
    fn visit(url: &str, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            let db = BrowserDb::global(cx);
            cx.update_global::<BrowsingHistory, _>(|history, cx| {
                history.record(url, None, true, &db, cx)
            });
        });
    }

    fn stored_history(cx: &mut VisualTestContext) -> Vec<crate::address::HistoryEntry> {
        cx.run_until_parked();
        let db = cx.update(|_, cx| BrowserDb::global(cx));
        db.history_entries(MAX_HISTORY_ROWS)
    }

    #[gpui::test]
    async fn favicon_event_updates_the_tab(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let view = &views[0];
        let icon_updates = Rc::new(Cell::new(0));
        let saved_updates = Rc::new(Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            let (icon_updates, saved_updates) = (icon_updates.clone(), saved_updates.clone());
            cx.subscribe(view, move |_, event: &BrowserEvent, _| match event {
                BrowserEvent::IconChanged => icon_updates.set(icon_updates.get() + 1),
                BrowserEvent::TitleChanged => saved_updates.set(saved_updates.get() + 1),
            })
        });

        // A tab that has not heard of an icon shows the globe through the tab's icon.
        let globe = cx.update(|window, cx| view.read(cx).tab_icon(window, cx));
        assert!(globe.is_some());

        host_event(view, HostEvent::Favicon(Some(PNG.to_vec())), cx);
        assert_eq!(icon_updates.get(), 1, "the tab is redrawn");
        assert_eq!(saved_updates.get(), 0, "an icon is not something to save");
        view.read_with(cx, |view, _| assert!(view.favicon.is_some()));
        let icon = cx.update(|window, cx| view.read(cx).tab_icon(window, cx));
        assert!(
            icon.is_none(),
            "the page's icon is drawn by the tab's content"
        );

        // An icon belongs to a site: going elsewhere brings the globe back.
        host_event(
            view,
            HostEvent::SourceChanged("https://example.com/".into()),
            cx,
        );
        view.read_with(cx, |view, _| assert!(view.favicon.is_none()));

        // A page without an icon says so with no data.
        host_event(view, HostEvent::Favicon(Some(PNG.to_vec())), cx);
        host_event(view, HostEvent::Favicon(None), cx);
        view.read_with(cx, |view, _| assert!(view.favicon.is_none()));
    }

    #[gpui::test]
    async fn icons_that_are_not_small_pngs_are_dropped(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let view = &views[0];
        let mut large = PNG.to_vec();
        large[16..20].copy_from_slice(&4096u32.to_be_bytes());
        for bytes in [
            large,
            b"<svg></svg>".to_vec(),
            Vec::new(),
            PNG[..10].to_vec(),
        ] {
            host_event(view, HostEvent::Favicon(Some(bytes)), cx);
            view.read_with(cx, |view, _| assert!(view.favicon.is_none()));
        }
        host_event(view, HostEvent::Favicon(Some(PNG.to_vec())), cx);
        view.read_with(cx, |view, _| assert!(view.favicon.is_some()));
    }

    /// Chinese, English and mixed, like the blog page a user opened.
    const LONG_TITLES: [&str; 3] = [
        "一个高效研发的制胜之道：游戏及应用性能优化记录分享与团队协作经验总结",
        "Getting Started with Performance Profiling for Games and Virtual Reality Applications",
        "一个高效研发的制胜之道 | UWA GOT Online功能说明 - UWA问答 | 博客 | 游戏及VR应用性能优化记录分享 | 侑虎科技",
    ];

    const PAGE: &str = "https://blog.example.com/archives/summary.html";

    /// The width of the tab's title as the tab bar draws it.
    fn drawn_title_width(cx: &mut VisualTestContext) -> Pixels {
        draw(cx);
        cx.debug_bounds(TAB_TITLE_SELECTOR)
            .expect("the tab bar draws the title")
            .size
            .width
    }

    fn text_width(text: &str, cx: &mut VisualTestContext) -> Pixels {
        cx.update(|window, cx| tab_title_width(&SharedString::from(text.to_string()), window, cx))
    }

    /// Layout puts edges on whole pixels.
    fn assert_about(width: Pixels, expected: Pixels, message: &str) {
        assert!(
            (width - expected).abs() <= px(1.),
            "{message}: {width:?}, expected {expected:?}"
        );
    }

    fn set_ui_font_size(size: f32, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.theme.ui_font_size = Some(size.into());
                })
            })
        });
        cx.run_until_parked();
    }

    fn max_title_width(cx: &mut VisualTestContext) -> Pixels {
        cx.update(|window, _| rems(12.5).to_pixels(window.rem_size()))
    }

    /// What the tab's tooltip shows, `None` for no tooltip; the tooltip
    /// itself is built too.
    fn tooltip(view: &Entity<BrowserView>, cx: &mut VisualTestContext) -> Option<TabTooltip> {
        cx.update(|window, cx| {
            let content = view.read(cx).tab_tooltip_content(cx);
            let shown = view
                .read(cx)
                .tab_tooltip(cx)
                .map(|tooltip| tooltip(window, cx));
            match content {
                Some(TabTooltipContent::Custom(build)) => {
                    build(window, cx);
                    assert!(shown.is_some());
                }
                None => assert!(shown.is_none()),
                Some(_) => panic!("the tooltip measures the title when it is shown"),
            }
            shown
        })
    }

    fn shows(title: Option<&str>, url: &str) -> Option<TabTooltip> {
        Some(TabTooltip {
            title: title.map(|title| SharedString::from(title.to_string())),
            url: url.to_string().into(),
        })
    }

    /// The width of the tab's label, which runs past the title's room unless
    /// it is cut.
    fn drawn_label_width(cx: &mut VisualTestContext) -> Pixels {
        draw(cx);
        let start = cx
            .debug_bounds(TAB_TITLE_SELECTOR)
            .expect("the tab bar draws the title");
        let end = cx
            .debug_bounds(TAB_TITLE_END_SELECTOR)
            .expect("the tab bar draws the title");
        end.origin.x - start.origin.x
    }

    #[gpui::test]
    async fn a_long_title_is_cut_in_the_tab_bar(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[PAGE], cx).await;
        let view = &views[0];
        let max_width = max_title_width(cx);

        for with_icon in [false, true] {
            if with_icon {
                host_event(view, HostEvent::Favicon(Some(PNG.to_vec())), cx);
            }
            for title in LONG_TITLES {
                host_event(view, HostEvent::TitleChanged(title.to_string()), cx);
                assert!(text_width(title, cx) > max_width, "{title} is long");
                assert_eq!(
                    drawn_title_width(cx),
                    max_width,
                    "{title} (with the page's icon: {with_icon})"
                );
                assert_about(drawn_label_width(cx), max_width, "the label is cut too");
                assert_eq!(
                    tooltip(view, cx),
                    shows(Some(title), PAGE),
                    "the tooltip has the whole title over the address"
                );
            }
        }
    }

    #[gpui::test]
    async fn a_short_title_keeps_the_tab_narrow(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[PAGE], cx).await;
        let view = &views[0];
        for title in ["示例", "Example", "示例 Example"] {
            host_event(view, HostEvent::TitleChanged(title.to_string()), cx);
            assert_about(drawn_title_width(cx), text_width(title, cx), title);
            assert_about(drawn_label_width(cx), text_width(title, cx), title);
            assert_eq!(tooltip(view, cx), shows(None, PAGE), "only the address");
        }
    }

    #[gpui::test]
    async fn a_tab_without_a_title_shows_only_the_address(cx: &mut TestAppContext) {
        init_test(cx);
        let long_address = format!("{PAGE}?{}", "query=value&".repeat(20));
        let (views, cx) = open_tabs(&[long_address.as_str()], cx).await;
        let view = &views[0];

        // The address the tab shows is cut like a title, and the tooltip is
        // the address alone.
        assert_eq!(drawn_title_width(cx), max_title_width(cx));
        assert_about(
            drawn_label_width(cx),
            max_title_width(cx),
            "the label is cut",
        );
        assert_eq!(tooltip(view, cx), shows(None, &long_address));
    }

    #[gpui::test]
    async fn a_new_tab_has_no_tooltip(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[""], cx).await;
        assert_eq!(tooltip(&views[0], cx), None);
    }

    /// A title with line breaks and tabs is one line in the tab, measured as
    /// it is shown.
    #[gpui::test]
    async fn a_title_with_line_breaks_is_one_line(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[PAGE], cx).await;
        let view = &views[0];
        let long = "First line of a long title\n\tand a second line after a tab";
        host_event(view, HostEvent::TitleChanged(long.to_string()), cx);
        assert_eq!(drawn_title_width(cx), max_title_width(cx));
        assert_eq!(tooltip(view, cx), shows(Some(long), PAGE));

        let short = "One\nTwo";
        host_event(view, HostEvent::TitleChanged(short.to_string()), cx);
        assert_about(
            drawn_title_width(cx),
            text_width("One\u{23ce}Two", cx),
            short,
        );
        assert_eq!(tooltip(view, cx), shows(None, PAGE));
    }

    #[gpui::test]
    async fn the_tab_switcher_shows_the_whole_title(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[PAGE], cx).await;
        let view = &views[0];
        let title = LONG_TITLES[2];
        host_event(view, HostEvent::TitleChanged(title.to_string()), cx);
        let (_, hitbox) = cx.draw(
            gpui::point(px(0.), px(0.)),
            gpui::size(
                gpui::AvailableSpace::MaxContent,
                gpui::AvailableSpace::MaxContent,
            ),
            |window, cx| {
                // What the tab switcher asks for.
                let params = TabContentParams {
                    max_title_len: Some(usize::MAX),
                    truncate_title_middle: true,
                    ..Default::default()
                };
                h_flex()
                    .occlude()
                    .child(view.read(cx).tab_content(params, window, cx))
            },
        );
        let width = hitbox
            .expect("an occluding element has a hitbox")
            .bounds
            .size
            .width;
        assert_about(width, text_width(title, cx), "the whole title");
        assert!(width > max_title_width(cx));
    }

    #[gpui::test]
    async fn a_larger_ui_font_shows_as_much_of_the_title(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[PAGE], cx).await;
        let view = &views[0];
        let title = LONG_TITLES[0];
        host_event(view, HostEvent::TitleChanged(title.to_string()), cx);
        set_ui_font_size(16., cx);
        let default_width = drawn_title_width(cx);
        let default_text = text_width(title, cx);

        set_ui_font_size(20., cx);
        let larger_width = drawn_title_width(cx);
        let larger_text = text_width(title, cx);

        assert_eq!(default_width, px(200.));
        assert_eq!(larger_width, px(250.));
        // Text and room grow alike: the tab shows as much of the title.
        assert!((larger_text / default_text - larger_width / default_width).abs() < 1e-4);
    }

    #[gpui::test]
    async fn new_tab_shows_the_globe_and_its_title(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[""], cx).await;
        let view = &views[0];
        cx.update(|window, cx| {
            let view = view.read(cx);
            assert!(view.tab_icon(window, cx).is_some());
            assert_eq!(
                view.tab_content_text(0, cx).as_ref(),
                tr("New Tab", "新标签页")
            );
        });
    }

    #[gpui::test]
    async fn address_bar_suggests_open_tabs_then_visited_pages(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) =
            open_tabs(&["", "http://localhost:5173/", "https://example.com/"], cx).await;
        let (address, todo) = (&views[0], &views[1]);
        host_event(todo, HostEvent::TitleChanged("Todo".into()), cx);
        for (url, visits) in [
            ("http://localhost:3000/docs", 2),
            ("http://localhost:8080/", 1),
            ("http://localhost:5173/", 4),
            ("https://example.com/", 9),
        ] {
            for _ in 0..visits {
                visit(url, cx);
            }
        }

        typed(address, "loc", cx);
        assert_eq!(
            suggested(address, cx),
            [
                "http://localhost:5173/",
                "http://localhost:3000/docs",
                "http://localhost:8080/"
            ]
        );
        assert_eq!(selected(address, cx), None, "Enter opens what was typed");

        // Nothing is suggested for no text.
        typed(address, "", cx);
        assert!(suggested(address, cx).is_empty());

        // Down chooses, Enter opens the choice in this tab.
        typed(address, "localhost:3", cx);
        cx.simulate_keystrokes("down");
        assert_eq!(selected(address, cx), Some(0));
        cx.dispatch_action(menu::Confirm);
        address.read_with(cx, |view, _| {
            assert_eq!(view.url(), "http://localhost:3000/docs");
            assert!(view.suggestions.is_empty());
        });
    }

    #[gpui::test]
    async fn an_open_tab_without_a_title_is_listed_by_its_address_only(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["", "http://localhost:5173/"], cx).await;
        // The web view calls a page with no title by its address.
        host_event(
            &views[1],
            HostEvent::TitleChanged("localhost:5173/".into()),
            cx,
        );
        typed(&views[0], "5173", cx);
        views[0].read_with(cx, |view, _| {
            assert_eq!(view.suggestions.len(), 1);
            assert_eq!(view.suggestions[0].title, "");
        });
    }

    #[gpui::test]
    async fn arrow_keys_choose_and_wrap_around(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["", "http://localhost:5173/"], cx).await;
        let address = &views[0];
        visit("http://localhost:3000/docs", cx);
        visit("http://localhost:8080/", cx);
        typed(address, "loc", cx);
        assert_eq!(suggested(address, cx).len(), 3);

        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("down");
        assert_eq!(selected(address, cx), Some(1));
        cx.simulate_keystrokes("up");
        assert_eq!(selected(address, cx), Some(0));
        cx.simulate_keystrokes("up");
        assert_eq!(
            selected(address, cx),
            Some(2),
            "up from the first goes to the last"
        );
        cx.simulate_keystrokes("down");
        assert_eq!(
            selected(address, cx),
            Some(0),
            "down from the last goes to the first"
        );

        // With the address as typed, Enter opens that, not a suggestion.
        typed(address, "localhost:9", cx);
        assert_eq!(selected(address, cx), None);
        cx.dispatch_action(menu::Confirm);
        address.read_with(cx, |view, _| assert_eq!(view.url(), "http://localhost:9/"));
    }

    #[gpui::test]
    async fn clicking_a_suggestion_opens_it(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["", "http://localhost:5173/"], cx).await;
        let address = &views[0];
        visit("http://localhost:3000/docs", cx);
        typed(address, "loc", cx);
        cx.run_until_parked();
        let row = cx
            .debug_bounds("browser-suggestion-1")
            .expect("the list is drawn");
        cx.simulate_click(row.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        address.read_with(cx, |view, _| {
            assert_eq!(view.url(), "http://localhost:3000/docs");
            assert!(view.suggestions.is_empty());
        });
    }

    #[gpui::test]
    async fn choosing_an_open_tab_switches_to_it(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["", "http://localhost:5173/"], cx).await;
        let (address, todo) = (&views[0], &views[1]);
        let active = |cx: &mut VisualTestContext| {
            address.read_with(cx, |view, cx| {
                view.workspace
                    .upgrade()
                    .and_then(|workspace| workspace.read(cx).active_item(cx))
                    .map(|item| item.item_id())
            })
        };
        // The newest tab is the active one; go back to the first.
        let workspace = address.read_with(cx, |view, _| view.workspace.upgrade().expect("open"));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(address, true, true, window, cx)
        });
        assert_eq!(active(cx), Some(address.entity_id()));

        typed(address, "5173", cx);
        cx.simulate_keystrokes("down");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(active(cx), Some(todo.entity_id()));
        address.read_with(cx, |view, _| {
            assert_eq!(view.url(), "", "this tab keeps its address")
        });
    }

    #[gpui::test]
    async fn a_tab_gone_since_is_opened_here_instead(cx: &mut TestAppContext) {
        init_test(cx);
        let (mut views, cx) = open_tabs(&["", "http://localhost:5173/"], cx).await;
        let todo = views.pop().expect("two tabs");
        let address = &views[0];
        typed(address, "5173", cx);
        assert_eq!(suggested(address, cx), ["http://localhost:5173/"]);
        // The tab goes away while the list is shown.
        address.update(cx, |view, _| view.suggestion_tabs.clear());
        drop(todo);
        cx.simulate_keystrokes("down");
        cx.dispatch_action(menu::Confirm);
        address.read_with(cx, |view, _| {
            assert_eq!(view.url(), "http://localhost:5173/")
        });
    }

    #[gpui::test]
    async fn escape_closes_the_list_and_keeps_the_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["", "http://localhost:5173/"], cx).await;
        let address = &views[0];
        typed(address, "local", cx);
        assert_eq!(suggested(address, cx).len(), 1);
        cx.dispatch_action(menu::Cancel);
        assert!(suggested(address, cx).is_empty());
        address.read_with(cx, |view, cx| {
            assert_eq!(view.address_editor.read(cx).text(cx), "local");
        });
    }

    #[gpui::test]
    async fn pages_visited_long_ago_are_still_found(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&[""], cx).await;
        let address = &views[0];
        visit("https://needle.example/", cx);
        // More pages than the address bar once read, each visited more often.
        for index in 0..600 {
            for _ in 0..3 {
                visit(&format!("http://site{index}.test/"), cx);
            }
        }
        typed(address, "needle", cx);
        assert_eq!(suggested(address, cx), ["https://needle.example/"]);

        // Nor is it lost at the next start.
        let stored = stored_history(cx);
        assert!(
            stored
                .iter()
                .any(|entry| entry.url == "https://needle.example/")
        );
        let mut restarted = crate::persistence::BrowsingHistory::default();
        restarted.merge_loaded(stored);
        assert!(
            restarted
                .entries()
                .iter()
                .any(|entry| entry.url == "https://needle.example/")
        );
    }

    #[gpui::test]
    async fn history_is_cleaned_up_only_past_its_limit(cx: &mut TestAppContext) {
        init_test(cx);
        let (_views, cx) = open_tabs(&[""], cx).await;
        let db = cx.update(|_, cx| BrowserDb::global(cx));
        let mut history = crate::persistence::BrowsingHistory::with_limits(10, 6);
        cx.update(|_, cx| {
            for index in 0..10 {
                history.record(&format!("http://site{index}.test/"), None, true, &db, cx);
            }
        });
        assert_eq!(history.entries().len(), 10, "at the limit nothing goes");
        cx.run_until_parked();
        cx.update(|_, cx| history.record("http://site10.test/", None, true, &db, cx));
        assert_eq!(history.entries().len(), 6);
        cx.run_until_parked();
        assert_eq!(db.history_entries(100).len(), 6, "the database follows");
    }

    #[gpui::test]
    async fn zoom_is_remembered_for_each_site(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(
            &[
                "http://localhost:5173/",
                "http://localhost:3000/",
                "https://example.com/",
            ],
            cx,
        )
        .await;
        let (first, second, other) = (&views[0], &views[1], &views[2]);
        let requests = |view: &Entity<BrowserView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.zoom_requests.clone())
        };
        host_event(
            first,
            HostEvent::SourceChanged("http://localhost:5173/".into()),
            cx,
        );
        host_event(first, HostEvent::Loading(false), cx);
        assert!(requests(first, cx).is_empty(), "100% needs no change");

        host_event(first, HostEvent::ZoomChanged(0.9), cx);
        cx.run_until_parked();
        first.read_with(cx, |view, _| assert_eq!(view.zoom_percent, 90));

        // A tab that opens the same site, whatever the port, gets that zoom.
        host_event(
            second,
            HostEvent::SourceChanged("http://localhost:3000/".into()),
            cx,
        );
        assert_eq!(requests(second, cx), [90]);
        host_event(second, HostEvent::ZoomChanged(0.9), cx);
        second.read_with(cx, |view, _| assert_eq!(view.zoom_percent, 90));

        // Another site is left alone.
        host_event(
            other,
            HostEvent::SourceChanged("https://example.com/".into()),
            cx,
        );
        assert!(requests(other, cx).is_empty());

        // What the database has is what the next start finds.
        let db = cx.update(|_, cx| BrowserDb::global(cx));
        assert_eq!(SiteZoom::load(&db).percent("localhost"), 90);
        assert_eq!(SiteZoom::load(&db).percent("example.com"), 100);
    }

    #[gpui::test]
    async fn zooming_while_the_page_loads_is_kept(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let view = &views[0];
        host_event(
            view,
            HostEvent::SourceChanged("http://localhost:5173/".into()),
            cx,
        );
        host_event(view, HostEvent::Loading(true), cx);
        host_event(view, HostEvent::ZoomChanged(0.8), cx);
        cx.run_until_parked();
        let db = cx.update(|_, cx| BrowserDb::global(cx));
        assert_eq!(SiteZoom::load(&db).percent("localhost"), 80);
    }

    #[gpui::test]
    async fn pages_that_are_no_site_keep_their_zoom(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["file:///C:/site/index.html"], cx).await;
        let view = &views[0];
        host_event(
            view,
            HostEvent::SourceChanged("file:///C:/site/index.html".into()),
            cx,
        );
        host_event(view, HostEvent::ZoomChanged(0.8), cx);
        host_event(view, HostEvent::Loading(false), cx);
        host_event(view, HostEvent::Loading(true), cx);
        host_event(view, HostEvent::Loading(false), cx);
        view.read_with(cx, |view, _| {
            assert!(view.zoom_requests.is_empty(), "{:?}", view.zoom_requests);
            assert_eq!(view.zoom_percent, 80);
        });
    }

    #[gpui::test]
    async fn the_zoom_button_goes_back_to_100_for_the_site(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) =
            open_tabs(&["http://localhost:5173/", "http://localhost:3000/"], cx).await;
        let (first, second) = (&views[0], &views[1]);
        for (view, url) in [
            (first, "http://localhost:5173/"),
            (second, "http://localhost:3000/"),
        ] {
            host_event(view, HostEvent::SourceChanged(url.into()), cx);
        }
        host_event(first, HostEvent::ZoomChanged(0.9), cx);
        cx.run_until_parked();

        first.update(cx, |view, cx| view.reset_zoom(cx));
        cx.run_until_parked();
        first.read_with(cx, |view, _| {
            assert_eq!(view.zoom_percent, 100);
            assert_eq!(view.zoom_requests.last(), Some(&100));
        });
        // The web view's own report of the change is not another choice.
        host_event(first, HostEvent::ZoomChanged(1.0), cx);
        let db = cx.update(|_, cx| BrowserDb::global(cx));
        assert_eq!(SiteZoom::load(&db).percent("localhost"), 100);
        second.read_with(cx, |view, cx| assert_eq!(view.site_zoom_percent(cx), 100));
    }

    #[gpui::test]
    async fn pages_that_loaded_are_in_the_history_until_it_is_cleared(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(
            &[
                "http://localhost:5173/",
                "about:blank",
                "file:///C:/reports/a.pdf",
                "http://localhost:1/",
                "",
            ],
            cx,
        )
        .await;
        for view in &views[..3] {
            host_event(view, HostEvent::NavigationSucceeded, cx);
        }
        // A page that failed to load is not a place that was visited.
        host_event(&views[3], HostEvent::Loading(false), cx);
        let urls = |cx: &mut VisualTestContext| -> Vec<String> {
            stored_history(cx)
                .into_iter()
                .map(|entry| entry.url)
                .collect()
        };
        assert_eq!(urls(cx), ["http://localhost:5173/"]);

        // A reload is the same visit; coming back later is another.
        host_event(&views[0], HostEvent::NavigationSucceeded, cx);
        assert_eq!(stored_history(cx)[0].visits, 1);
        host_event(
            &views[0],
            HostEvent::SourceChanged("http://localhost:5173/other".into()),
            cx,
        );
        host_event(&views[0], HostEvent::NavigationSucceeded, cx);
        host_event(
            &views[0],
            HostEvent::SourceChanged("http://localhost:5173/".into()),
            cx,
        );
        host_event(&views[0], HostEvent::NavigationSucceeded, cx);
        let visits: Vec<_> = stored_history(cx)
            .into_iter()
            .filter(|entry| entry.url == "http://localhost:5173/")
            .map(|entry| entry.visits)
            .collect();
        assert_eq!(visits, [2]);

        // The list shown now loses the visited pages when the history goes.
        let address = &views[4];
        typed(address, "5173", cx);
        assert_eq!(suggested(address, cx).len(), 2);
        cx.update(|window, cx| window.dispatch_action(Box::new(ClearBrowsingHistory), cx));
        cx.run_until_parked();
        assert!(urls(cx).is_empty());
        assert_eq!(
            suggested(address, cx),
            ["http://localhost:5173/"],
            "only the open tab is left"
        );
        typed(address, "other", cx);
        assert!(suggested(address, cx).is_empty());
    }

    /// A tab an agent opens, with the agents' browsing data, in the window of `tab`.
    fn open_agent_tab(
        tab: &Entity<BrowserView>,
        cx: &mut VisualTestContext,
    ) -> Entity<BrowserView> {
        let workspace = tab.read_with(cx, |view, _| view.workspace.upgrade().expect("open"));
        workspace.update_in(cx, |workspace, window, cx| {
            let weak = cx.entity().downgrade();
            let view = cx.new(|cx| BrowserView::for_agent("claude".into(), weak, window, cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        })
    }

    #[gpui::test]
    async fn pages_of_an_agent_profile_tab_stay_out_of_the_history(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let agent = open_agent_tab(&views[0], cx);
        assert_eq!(agent.read_with(cx, |view, _| view.profile), Profile::Agent);
        host_event(
            &agent,
            HostEvent::SourceChanged("http://localhost:3000/".into()),
            cx,
        );
        host_event(&agent, HostEvent::NavigationSucceeded, cx);
        host_event(&agent, HostEvent::TitleChanged("Agent page".into()), cx);
        assert!(stored_history(cx).is_empty(), "{:?}", stored_history(cx));

        // The person's tab next to it still counts its visit.
        host_event(&views[0], HostEvent::NavigationSucceeded, cx);
        let urls: Vec<_> = stored_history(cx)
            .into_iter()
            .map(|entry| entry.url)
            .collect();
        assert_eq!(urls, ["http://localhost:5173/"]);
    }

    #[gpui::test]
    async fn clearing_the_history_clears_each_profile_once(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) =
            open_tabs(&["http://localhost:5173/", "http://localhost:3000/"], cx).await;
        let first_agent = open_agent_tab(&views[0], cx);
        let second_agent = open_agent_tab(&views[0], cx);
        let tabs = [&views[0], &views[1], &first_agent, &second_agent];
        let clears: Vec<Rc<Cell<usize>>> = tabs.iter().map(|_| Rc::default()).collect();
        for (tab, count) in tabs.iter().zip(&clears) {
            tab.update(cx, |tab, _| {
                tab.web_view_history_clears = Some(count.clone())
            });
        }

        cx.update(|window, cx| window.dispatch_action(Box::new(ClearBrowsingHistory), cx));
        cx.run_until_parked();
        let counts = |clears: &[Rc<Cell<usize>>]| {
            clears.iter().map(|count| count.get()).collect::<Vec<_>>()
        };
        let by_profile = |counts: &[usize]| (counts[0] + counts[1], counts[2] + counts[3]);
        let first = counts(&clears);
        assert_eq!(
            by_profile(&first),
            (1, 1),
            "once for User, once for Agent: {first:?}"
        );

        // A second clear does it again, still once for each.
        cx.update(|window, cx| window.dispatch_action(Box::new(ClearBrowsingHistory), cx));
        cx.run_until_parked();
        let second = counts(&clears);
        assert_eq!(by_profile(&second), (2, 2), "{second:?}");
    }

    #[gpui::test]
    async fn a_restored_tab_is_listed_but_not_counted(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let view = &views[0];
        // What the tab does when it comes back at start.
        view.update(cx, |view, _| {
            view.counted_url = Some("http://localhost:5173/".into())
        });
        host_event(view, HostEvent::NavigationSucceeded, cx);
        let entries = stored_history(cx);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].visits, 1);
    }

    #[gpui::test]
    async fn history_keeps_the_title_the_page_has_now(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let view = &views[0];
        // A page with no title is called by its address.
        host_event(view, HostEvent::TitleChanged("localhost:5173/".into()), cx);
        host_event(view, HostEvent::NavigationSucceeded, cx);
        assert_eq!(stored_history(cx)[0].title, "");

        host_event(view, HostEvent::TitleChanged("Todo".into()), cx);
        assert_eq!(stored_history(cx)[0].title, "Todo");
        host_event(view, HostEvent::TitleChanged("Todo (3)".into()), cx);
        assert_eq!(stored_history(cx)[0].title, "Todo (3)");

        // A page that is not in the history is not added by its title.
        host_event(
            view,
            HostEvent::SourceChanged("http://localhost:9/".into()),
            cx,
        );
        host_event(view, HostEvent::TitleChanged("Elsewhere".into()), cx);
        assert_eq!(stored_history(cx).len(), 1);
    }

    #[gpui::test]
    async fn history_leaves_out_passwords_and_fragments(cx: &mut TestAppContext) {
        init_test(cx);
        let (views, cx) = open_tabs(&["http://localhost:5173/"], cx).await;
        let view = &views[0];
        host_event(
            view,
            HostEvent::SourceChanged("https://user:secret@example.com/a?b=1#token".into()),
            cx,
        );
        host_event(view, HostEvent::NavigationSucceeded, cx);
        let urls: Vec<_> = stored_history(cx)
            .into_iter()
            .map(|entry| entry.url)
            .collect();
        assert_eq!(urls, ["https://example.com/a?b=1"]);
    }

    /// A tab with no page behind it (the test window has none to host), fed
    /// the events a real page's web view reports.
    fn tab(cx: &mut TestAppContext) -> (Entity<BrowserView>, &mut gpui::VisualTestContext) {
        init_test(cx);
        cx.add_window_view(|window, cx| {
            BrowserView::new(None, WeakEntity::new_invalid(), window, cx)
        })
    }

    fn event(view: &Entity<BrowserView>, cx: &mut gpui::VisualTestContext, event: HostEvent) {
        view.update_in(cx, |view, window, cx| {
            view.handle_host_event(event, window, cx)
        });
    }

    fn report(
        view: &Entity<BrowserView>,
        cx: &mut gpui::VisualTestContext,
        method: &str,
        params: serde_json::Value,
    ) {
        event(
            view,
            cx,
            HostEvent::DevTools {
                name: method.into(),
                params: params.to_string(),
            },
        );
    }

    fn type_error() -> serde_json::Value {
        json!({"exceptionDetails": {
            "text": "Uncaught", "lineNumber": 41, "url": "http://127.0.0.1:5173/src/App.tsx",
            "exception": {"type": "object", "description":
                "TypeError: Cannot read properties of undefined (reading 'map')\n    at App"},
        }})
    }

    fn failed_request(view: &Entity<BrowserView>, cx: &mut gpui::VisualTestContext) {
        let url = "http://127.0.0.1:5173/api/todos";
        report(
            view,
            cx,
            "Network.requestWillBeSent",
            json!({"requestId": "1", "timestamp": 10.0, "request": {"method": "GET", "url": url}}),
        );
        report(
            view,
            cx,
            "Network.responseReceived",
            json!({"requestId": "1", "timestamp": 10.12, "response": {"status": 500, "url": url}}),
        );
    }

    fn issue_count(view: &Entity<BrowserView>, cx: &mut gpui::VisualTestContext) -> usize {
        view.read_with(cx, |view, _| view.page_log.len())
    }

    #[gpui::test]
    async fn a_page_with_an_error_and_a_500_has_two_issues(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        assert_eq!(issue_count(&view, cx), 0);
        report(&view, cx, "Runtime.exceptionThrown", type_error());
        failed_request(&view, cx);
        let issues = view.read_with(cx, |view, _| view.page_log.to_page_issues());
        assert_eq!(
            issues,
            vec![
                PageIssue::Console {
                    message: "TypeError: Cannot read properties of undefined (reading 'map')"
                        .into(),
                    location: Some("src/App.tsx:42".into()),
                },
                PageIssue::Request {
                    method: "GET".into(),
                    path: "/api/todos".into(),
                    status: "500".into(),
                },
            ]
        );
    }

    #[gpui::test]
    async fn going_to_another_page_clears_the_issues(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        event(
            &view,
            cx,
            HostEvent::SourceChanged("http://127.0.0.1:5173/docs".into()),
        );
        report(&view, cx, "Runtime.exceptionThrown", type_error());
        // Scrolling to a heading stays on the page.
        event(
            &view,
            cx,
            HostEvent::Navigating("http://127.0.0.1:5173/docs#install".into()),
        );
        event(&view, cx, HostEvent::ContentLoading);
        assert_eq!(issue_count(&view, cx), 1);
        // A page that is on its way is not here yet, and a navigation can be cancelled.
        event(
            &view,
            cx,
            HostEvent::Navigating("http://127.0.0.1:5173/other".into()),
        );
        assert_eq!(issue_count(&view, cx), 1);
        event(&view, cx, HostEvent::ContentLoading);
        assert_eq!(issue_count(&view, cx), 0);
    }

    #[gpui::test]
    async fn reloading_the_same_address_clears_the_issues(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        let address = "http://127.0.0.1:5173/docs";
        event(&view, cx, HostEvent::SourceChanged(address.into()));
        report(&view, cx, "Runtime.exceptionThrown", type_error());
        assert_eq!(issue_count(&view, cx), 1);
        event(&view, cx, HostEvent::Navigating(address.into()));
        event(&view, cx, HostEvent::ContentLoading);
        assert_eq!(issue_count(&view, cx), 0);
    }

    #[gpui::test]
    async fn the_page_keeps_only_the_last_fifty_issues(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        for index in 0..60 {
            report(
                &view,
                cx,
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": format!("e{index}")}]}),
            );
        }
        let issues = view.read_with(cx, |view, _| view.page_log.to_page_issues());
        assert_eq!(issues.len(), 50);
        assert_eq!(
            issues.first(),
            Some(&PageIssue::Console {
                message: "e10".into(),
                location: None
            })
        );
    }

    #[allow(clippy::type_complexity)]
    fn record_actions(
        cx: &mut gpui::VisualTestContext,
    ) -> (
        Rc<RefCell<Vec<SendPageReportToAgent>>>,
        Rc<RefCell<Vec<SendPageCommentsToAgent>>>,
    ) {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let comments = Rc::new(RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let sink = reports.clone();
            cx.on_action(move |action: &SendPageReportToAgent, _| {
                sink.borrow_mut().push(action.clone())
            });
            let sink = comments.clone();
            cx.on_action(move |action: &SendPageCommentsToAgent, _| {
                sink.borrow_mut().push(action.clone())
            });
        });
        (reports, comments)
    }

    #[gpui::test]
    async fn the_errors_are_sent_alone_and_with_comments(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        let (reports, comments) = record_actions(cx);
        event(
            &view,
            cx,
            HostEvent::SourceChanged("http://127.0.0.1:5173/".into()),
        );
        // Nothing to send: nothing goes.
        view.update_in(cx, |view, window, cx| view.send_issues(false, window, cx));
        cx.run_until_parked();
        assert!(reports.borrow().is_empty());

        report(&view, cx, "Runtime.exceptionThrown", type_error());
        failed_request(&view, cx);
        view.update_in(cx, |view, window, cx| view.send_issues(false, window, cx));
        cx.run_until_parked();
        {
            let sent = reports.borrow();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].url, "http://127.0.0.1:5173/");
            assert_eq!(sent[0].screenshot, None);
            assert_eq!(sent[0].issues.len(), 2);
        }

        // Comments on picked elements bring the errors along, unless that is turned off.
        let comment = PageComment {
            selector: "button.add".into(),
            comment: "contrast".into(),
            ..Default::default()
        };
        view.update_in(cx, |view, window, cx| {
            view.comments.push(comment.clone());
            view.send(false, window, cx)
        });
        view.update_in(cx, |view, window, cx| {
            view.attach_errors = false;
            view.comments.push(comment.clone());
            view.send(false, window, cx)
        });
        cx.run_until_parked();
        let sent = comments.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].issues.len(), 2);
        assert!(sent[1].issues.is_empty());
    }

    #[gpui::test]
    async fn a_screenshot_of_a_page_that_is_not_ready_changes_nothing(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        view.update_in(cx, |view, window, cx| {
            view.capture_full_page(&CaptureFullPage, window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.shot.is_none());
            assert!(!view.capturing);
            // The person is told, not left wondering.
            assert_eq!(view.shown_errors.len(), 1);
        });
    }

    #[gpui::test]
    async fn the_toolbar_shows_the_count_only_when_there_are_issues(cx: &mut TestAppContext) {
        let (view, cx) = tab(cx);
        let drawn = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("browser-issues-count").is_some()
        };
        assert!(!drawn(cx));
        report(&view, cx, "Runtime.exceptionThrown", type_error());
        failed_request(&view, cx);
        assert!(drawn(cx));
        view.update_in(cx, |view, _, cx| {
            view.page_log.clear();
            cx.notify();
        });
        assert!(!drawn(cx));
    }

    #[test]
    fn empty_tabs_are_restored_without_an_address() {
        assert_eq!(restored_address(Some(String::new())), None);
        assert_eq!(restored_address(None), None);
        assert_eq!(
            restored_address(Some("http://localhost:5173/".into())),
            Some("http://localhost:5173/".into())
        );
    }
}
