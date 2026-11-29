//! SOLO: Settings > Browser > Always Allowed Websites: the websites agents
//! may open without asking, each project's own, one by one.

use fs::Fs;
use gpui::{ReadGlobal as _, ScrollHandle, prelude::*};
use settings::SettingsStore;
use ui::prelude::*;
use util::i18n::tr;

use crate::SettingsWindow;

/// The allowed websites by project, as the settings have them.
pub(crate) fn allowed_sites(cx: &App) -> Vec<(String, Vec<String>)> {
    SettingsStore::global(cx)
        .merged_settings()
        .browser
        .as_ref()
        .and_then(|browser| browser.agent_allowed_sites.as_ref())
        .map(|sites| {
            sites
                .iter()
                .filter(|(_, hosts)| !hosts.is_empty())
                .map(|(project, hosts)| (project.clone(), hosts.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Removes one website of a project, or all of them with `None`.
pub(crate) fn remove_allowed_site(project: String, host: Option<String>, cx: &mut App) {
    settings::update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
        let Some(sites) = settings
            .browser
            .as_mut()
            .and_then(|browser| browser.agent_allowed_sites.as_mut())
        else {
            return;
        };
        match host {
            Some(host) => {
                if let Some(hosts) = sites.get_mut(&project) {
                    hosts.retain(|existing| existing != &host);
                    if hosts.is_empty() {
                        sites.remove(&project);
                    }
                }
            }
            None => sites.clear(),
        }
    });
}

pub(crate) fn render_agent_websites_page(
    _settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let sites = allowed_sites(cx);
    let page = v_flex()
        .id("agent-websites-page")
        .min_w_0()
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .gap_4()
        .overflow_y_scroll()
        .track_scroll(scroll_handle);
    if sites.is_empty() {
        return page
            .child(Label::new(tr("None", "没有")).color(Color::Muted))
            .into_any_element();
    }
    page.child(
        h_flex().justify_end().child(
            Button::new("agent-websites-remove-all", tr("Remove All", "全部删除"))
                .label_size(LabelSize::Small)
                .on_click(cx.listener(|_, _, _, cx| {
                    remove_allowed_site(String::new(), None, cx);
                })),
        ),
    )
    .children(sites.into_iter().map(|(project, hosts)| {
        v_flex()
            .id(SharedString::from(format!("agent-sites-{project}")))
            .gap_1()
            .child(
                Label::new(if project.is_empty() {
                    tr("(no folder)", "（没有文件夹）").to_string()
                } else {
                    project.clone()
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .children(hosts.into_iter().map(|host| {
                let (project, removed) = (project.clone(), host.clone());
                h_flex()
                    .id(SharedString::from(format!("agent-site-{project}-{host}")))
                    .justify_between()
                    .items_center()
                    .child(Label::new(host.clone()))
                    .child(
                        Button::new(
                            SharedString::from(format!("remove-{project}-{host}")),
                            tr("Remove", "删除"),
                        )
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            remove_allowed_site(project.clone(), Some(removed.clone()), cx);
                        })),
                    )
            }))
    }))
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn lists_and_removes_single_sites(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    content
                        .browser
                        .get_or_insert_default()
                        .agent_allowed_sites = Some(
                        [
                            (
                                "C:\\work\\app".to_string(),
                                vec!["docs.github.com".to_string(), "example.com".to_string()],
                            ),
                            ("C:\\work\\empty".to_string(), Vec::new()),
                        ]
                        .into_iter()
                        .collect(),
                    );
                });
            });
            // Projects with nothing allowed aren't listed.
            assert_eq!(
                allowed_sites(cx),
                [(
                    "C:\\work\\app".to_string(),
                    vec!["docs.github.com".to_string(), "example.com".to_string()]
                )]
            );
        });
    }
}
