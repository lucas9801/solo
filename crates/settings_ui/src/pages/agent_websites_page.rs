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
    use fs::FakeFs;
    use gpui::TestAppContext;

    fn sites(project: &str, hosts: &[&str]) -> (String, Vec<String>) {
        (
            project.to_string(),
            hosts.iter().map(|host| host.to_string()).collect(),
        )
    }

    #[gpui::test]
    async fn lists_sites_removes_one_and_removes_all(cx: &mut TestAppContext) {
        let settings_text = serde_json::json!({
            "browser": {
                "agent_allowed_sites": {
                    "C:\\work\\app": ["docs.github.com", "example.com"],
                    "C:\\work\\empty": [],
                    "C:\\work\\shop": ["stripe.com"],
                }
            }
        })
        .to_string();
        let fs = FakeFs::new(cx.executor());
        let settings_path = paths::settings_file();
        if let Some(directory) = settings_path.parent() {
            fs.insert_tree(directory, serde_json::json!({})).await;
        }
        fs.insert_file(settings_path, settings_text.clone().into_bytes())
            .await;
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(&settings_text, cx)
                .result()
                .expect("valid settings");
            cx.set_global(store);
            <dyn Fs>::set_global(fs.clone(), cx);
            // Projects with nothing allowed aren't listed.
            assert_eq!(
                allowed_sites(cx),
                [
                    sites("C:\\work\\app", &["docs.github.com", "example.com"]),
                    sites("C:\\work\\shop", &["stripe.com"]),
                ]
            );
        });

        // "Remove" beside one website: the project's others stay, and so do
        // other projects'.
        cx.update(|cx| {
            remove_allowed_site(
                "C:\\work\\app".to_string(),
                Some("example.com".to_string()),
                cx,
            )
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                allowed_sites(cx),
                [
                    sites("C:\\work\\app", &["docs.github.com"]),
                    sites("C:\\work\\shop", &["stripe.com"]),
                ]
            );
        });
        let saved = fs.load(settings_path).await.expect("settings file");
        assert!(!saved.contains("example.com"), "{saved}");
        assert!(saved.contains("docs.github.com"), "{saved}");

        // The project's last website: the project goes from the list.
        cx.update(|cx| {
            remove_allowed_site(
                "C:\\work\\shop".to_string(),
                Some("stripe.com".to_string()),
                cx,
            )
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                allowed_sites(cx),
                [sites("C:\\work\\app", &["docs.github.com"])]
            );
        });

        // "Remove All".
        cx.update(|cx| remove_allowed_site(String::new(), None, cx));
        cx.run_until_parked();
        cx.update(|cx| assert!(allowed_sites(cx).is_empty()));
        let saved = fs.load(settings_path).await.expect("settings file");
        assert!(!saved.contains("docs.github.com"), "{saved}");
    }
}
