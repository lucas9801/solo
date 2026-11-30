//! SOLO: the preview of a development server started in a terminal: a
//! button beside the terminal's directory (see `terminal::dev_server`), or
//! opening the page when the server starts, as the "dev server preview"
//! setting says.

use gpui::{
    Action as _, AnyElement, App, Entity, InteractiveElement as _, IntoElement, ParentElement,
    Styled, Window, div, px,
};
use settings::Settings as _;
use terminal::{DevServer, DevServerPreview, DevServerPreviewSettings, Terminal};
use theme::ActiveTheme as _;
use ui::{
    Color, ContextMenu, Icon, IconButton, IconName, IconPosition, IconSize, PopoverMenu, Tooltip,
    prelude::*,
};

use workspace::MultiWorkspace;

use crate::{TerminalView, input::TerminalInput};

/// Opens a page of a development server in Solo's browser, or switches to
/// the tab that has the server open.
pub(crate) fn open_preview(url: &str, in_background: bool, window: &mut Window, cx: &mut App) {
    let action = solo_actions::browser::OpenUrl {
        url: url.to_string(),
        alternate: false,
        in_background,
        in_solo: Some(true),
        reuse_origin: true,
    };
    if window.is_action_available(&action, cx) {
        window.dispatch_action(action.boxed_clone(), cx);
    } else {
        cx.open_url(url);
    }
}

/// The servers the button is for: all of them, or with the setting at
/// "open automatically" only those whose page wasn't opened (the window the
/// user works in wasn't this terminal's, say).
pub(crate) fn visible_servers(
    servers: &[DevServer],
    mode: DevServerPreview,
    terminal: &Terminal,
) -> Vec<DevServer> {
    match mode {
        DevServerPreview::Button => servers.to_vec(),
        DevServerPreview::AutoOpen => servers
            .iter()
            .filter(|server| !terminal.dev_server_was_auto_opened(&server.origin()))
            .cloned()
            .collect(),
        DevServerPreview::Off => Vec::new(),
    }
}

/// The server the button is for: the one picked from the menu while it runs,
/// otherwise the one printed last.
pub(crate) fn shown_server(servers: &[DevServer], chosen: Option<u16>) -> Option<&DevServer> {
    chosen
        .and_then(|port| servers.iter().find(|server| server.port == port))
        .or_else(|| servers.last())
}

pub(crate) fn preview_caption(chinese: bool) -> &'static str {
    if chinese { "预览" } else { "Preview" }
}

fn preview_tooltip(url: &str, chinese: bool) -> String {
    if chinese {
        format!("在 Solo 里打开 {url}")
    } else {
        format!("Open {url} in Solo")
    }
}

/// What the button's menu lists, the latest server first: the port, its
/// label, and whether it is the one the button is for.
pub(crate) fn menu_entries(servers: &[DevServer], shown: u16) -> Vec<(u16, String, bool)> {
    servers
        .iter()
        .rev()
        .map(|server| (server.port, server.label(), server.port == shown))
        .collect()
}

/// The preview button for the servers of `terminal`, if the setting asks for
/// one and there is a server to show.
pub(crate) fn render_preview_button(
    input: &Entity<TerminalInput>,
    terminal: &Terminal,
    chosen: Option<u16>,
    cx: &App,
) -> Option<AnyElement> {
    let mode = DevServerPreviewSettings::get_global(cx).mode;
    let servers = visible_servers(terminal.dev_servers(), mode, terminal);
    let shown = shown_server(&servers, chosen)?.clone();
    let chinese = util::i18n::is_chinese();
    let colors = cx.theme().colors();
    let background = cx.theme().status().info_background;
    let url = shown.url();

    let button = h_flex()
        .id("dev-server-preview")
        .debug_selector(|| "dev-server-preview".to_string())
        .h(px(18.))
        .px_2()
        .gap(px(5.))
        .rounded_full()
        .bg(background)
        .text_color(colors.text_accent)
        .text_size(px(11.))
        .cursor_pointer()
        .hover(|style| style.opacity(0.8))
        .child(
            Icon::new(IconName::ToolWeb)
                .size(IconSize::XSmall)
                .color(Color::Accent),
        )
        .child(div().font_buffer(cx).child(shown.label()))
        .child(preview_caption(chinese))
        .tooltip(Tooltip::text(preview_tooltip(&url, chinese)))
        .on_click(move |_, window, cx| open_preview(&url, false, window, cx));

    let others = (servers.len() > 1).then(|| {
        let input = input.downgrade();
        let entries = menu_entries(&servers, shown.port);
        div()
            .debug_selector(|| "dev-server-preview-more".to_string())
            .child(
                PopoverMenu::new("dev-server-preview-ports")
                    .trigger_with_tooltip(
                        IconButton::new("dev-server-preview-more", IconName::ChevronDown)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted),
                        Tooltip::text(util::i18n::tr(
                            "Other servers in this terminal",
                            "这个终端里的其他服务器",
                        )),
                    )
                    .menu(move |window, cx| {
                        let input = input.clone();
                        let entries = entries.clone();
                        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                            for (port, label, is_shown) in entries {
                                let input = input.clone();
                                menu = menu.toggleable_entry(
                                    label,
                                    is_shown,
                                    IconPosition::Start,
                                    None,
                                    move |_, cx| {
                                        input
                                            .update(cx, |input, cx| input.choose_preview(port, cx))
                                            .ok();
                                    },
                                );
                            }
                            menu
                        }))
                    }),
            )
    });

    Some(
        h_flex()
            .gap_0p5()
            .child(button)
            .children(others)
            .into_any_element(),
    )
}

impl TerminalView {
    /// A development server started in the terminal: opens its page when the
    /// setting says so, but only in the workspace the window shows. Where it
    /// can't, the preview button stays (see [`visible_servers`]); a server
    /// of this terminal is opened once, whatever restarts.
    pub(crate) fn dev_server_started(
        &mut self,
        server: DevServer,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if DevServerPreviewSettings::get_global(cx).mode != DevServerPreview::AutoOpen {
            return;
        }
        let terminal = self.terminal.clone();
        if !terminal.read(cx).dev_server_may_auto_open(&server) {
            return;
        }
        // The workspace the window shows, not the one holding the focus: a
        // workspace's focus handle is its active pane's, and terminals sit in
        // the terminal panel's panes.
        let in_shown_workspace = self.workspace.upgrade().is_some_and(|workspace| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .is_some_and(|multi_workspace| multi_workspace.read(cx).workspace() == &workspace)
        });
        if !in_shown_workspace {
            return;
        }
        // Without moving focus: the user may be typing.
        open_preview(&server.url(), true, window, cx);
        terminal.update(cx, |terminal, cx| {
            terminal.mark_dev_server_auto_opened(server.origin(), cx)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(port: u16) -> DevServer {
        DevServer {
            port,
            scheme: "http",
            host: "localhost".to_string(),
            path: "/".to_string(),
        }
    }

    #[test]
    fn test_the_button_is_for_the_server_printed_last() {
        assert_eq!(shown_server(&[], None), None);
        let servers = [server(3000), server(5173)];
        assert_eq!(shown_server(&servers, None).map(|s| s.port), Some(5173));
    }

    #[test]
    fn test_the_chosen_server_counts_while_it_runs() {
        let servers = [server(3000), server(5173)];
        assert_eq!(
            shown_server(&servers, Some(3000)).map(|s| s.port),
            Some(3000)
        );
        let servers = [server(5173)];
        assert_eq!(
            shown_server(&servers, Some(3000)).map(|s| s.port),
            Some(5173)
        );
    }

    #[test]
    fn test_the_menu_lists_the_latest_first_and_marks_the_shown_one() {
        let servers = [server(3000), server(4000), server(5173)];
        assert_eq!(
            menu_entries(&servers, 3000),
            vec![
                (5173, "localhost:5173".to_string(), false),
                (4000, "localhost:4000".to_string(), false),
                (3000, "localhost:3000".to_string(), true),
            ]
        );
    }

    #[test]
    fn test_the_button_says_preview_in_both_languages() {
        assert_eq!(preview_caption(true), "预览");
        assert_eq!(preview_caption(false), "Preview");
        assert_eq!(
            preview_tooltip("http://localhost:5173/", true),
            "在 Solo 里打开 http://localhost:5173/"
        );
    }
}
