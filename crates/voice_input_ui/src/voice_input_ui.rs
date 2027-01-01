//! SOLO: the cards of voice input: the question before the model is
//! downloaded, the download's progress, and the messages (no microphone,
//! the download failed, nothing could be recognized). The state itself lives
//! in `voice_input`; the listening state shows where the recording started.

use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Window, px,
};
use theme::ActiveTheme as _;
use ui::{Button, ButtonStyle, prelude::*};
use util::i18n::tr;
use voice_input::{Notice, Phase, VoiceInput};
use workspace::notifications::{
    Notification, NotificationId, SuppressEvent, dismiss_app_notification, show_app_notification,
};

pub fn init(cx: &mut App) {
    let Some(voice_input) = voice_input::global(cx) else {
        return;
    };
    let mut shown = false;
    cx.observe(&voice_input, move |voice_input, cx| {
        let wanted = shows_card(voice_input.read(cx).phase());
        if wanted && !shown {
            shown = true;
            show_app_notification(notification_id(), cx, move |cx| {
                cx.new(|cx| VoiceCard::new(voice_input.clone(), cx))
            });
        } else if !wanted && shown {
            shown = false;
            dismiss_app_notification(&notification_id(), cx);
        }
    })
    .detach();
}

fn notification_id() -> NotificationId {
    NotificationId::named("voice-input".into())
}

fn shows_card(phase: &Phase) -> bool {
    matches!(
        phase,
        Phase::AskDownload | Phase::Downloading { .. } | Phase::Notice(_)
    )
}

struct VoiceCard {
    voice_input: Entity<VoiceInput>,
    focus_handle: FocusHandle,
    _subscription: gpui::Subscription,
}

impl VoiceCard {
    fn new(voice_input: Entity<VoiceInput>, cx: &mut Context<Self>) -> Self {
        let _subscription = cx.observe(&voice_input, |_, _, cx| cx.notify());
        Self {
            voice_input,
            focus_handle: cx.focus_handle(),
            _subscription,
        }
    }
}

impl EventEmitter<DismissEvent> for VoiceCard {}
impl EventEmitter<SuppressEvent> for VoiceCard {}
impl Notification for VoiceCard {}

impl Focusable for VoiceCard {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The question before the model is downloaded: what it is, where it comes
/// from (both sources), and that it stays on this computer.
fn ask_download_text(model: &voice_input::ModelInfo, chinese: bool) -> String {
    let [first, mirror] = voice_input::MODEL_SOURCES;
    if chinese {
        format!(
            "{}，{}，从 {first} 下载（连不上时改用 {mirror}）。支持{}。下载后不联网也能用，声音不会离开这台电脑。",
            model.label,
            model.size_text(),
            model.languages()
        )
    } else {
        format!(
            "{}, {}, from {first} (or {mirror} when it can't be reached). Supports {}. It works offline once downloaded, and your voice never leaves this computer.",
            model.label,
            model.size_text(),
            model.languages()
        )
    }
}

/// What can be done about a message, besides closing it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NoticeAction {
    OpenSoundSettings,
    OpenMicrophoneSettings,
    Retry,
}

impl NoticeAction {
    fn of(notice: &Notice) -> Option<Self> {
        match notice {
            Notice::NoMicrophone | Notice::MicrophoneNotOpened => Some(Self::OpenSoundSettings),
            Notice::MicrophoneNotAllowed => Some(Self::OpenMicrophoneSettings),
            Notice::DownloadFailed(_) => Some(Self::Retry),
            Notice::DownloadBlocked(_) | Notice::Failed(_) | Notice::NothingHeard => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::OpenSoundSettings => tr("Open sound settings", "打开声音设置"),
            Self::OpenMicrophoneSettings => tr("Open microphone settings", "打开麦克风设置"),
            Self::Retry => tr("Retry", "重试"),
        }
    }

    fn run(self, voice_input: &Entity<VoiceInput>, cx: &mut App) {
        let settings_page = match self {
            Self::OpenSoundSettings => "ms-settings:sound",
            Self::OpenMicrophoneSettings => "ms-settings:privacy-microphone",
            Self::Retry => {
                voice_input.update(cx, |voice_input, cx| voice_input.retry(cx));
                return;
            }
        };
        cx.open_url(settings_page);
        voice_input.update(cx, |voice_input, cx| voice_input.dismiss(cx));
    }
}

struct Card {
    icon: IconName,
    icon_color: Color,
    title: String,
    body: Option<String>,
    progress: Option<(f32, String)>,
    buttons: Vec<AnyElement>,
}

impl Render for VoiceCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let phase = self.voice_input.read(cx).phase().clone();
        let model = self.voice_input.read(cx).model_to_download(cx);
        let colors = cx.theme().colors();
        let voice_input = self.voice_input.clone();

        let card = match phase {
            Phase::AskDownload => Card {
                icon: IconName::Mic,
                icon_color: Color::Default,
                title: tr(
                    "Voice input needs to download a recognition model",
                    "语音输入要先下载识别模型",
                )
                .to_string(),
                body: Some(ask_download_text(model, util::i18n::is_chinese())),
                progress: None,
                buttons: vec![
                    Button::new("voice-cancel", tr("Cancel", "取消"))
                        .style(ButtonStyle::Subtle)
                        .on_click({
                            let voice_input = voice_input.clone();
                            move |_, _, cx| {
                                voice_input
                                    .update(cx, |voice_input, cx| voice_input.decline_download(cx))
                            }
                        })
                        .into_any_element(),
                    Button::new("voice-download", tr("Download", "下载"))
                        .style(ButtonStyle::Filled)
                        .on_click({
                            move |_, _, cx| {
                                voice_input
                                    .update(cx, |voice_input, cx| voice_input.confirm_download(cx))
                            }
                        })
                        .into_any_element(),
                ],
            },
            Phase::Downloading { received, total } => Card {
                icon: IconName::Download,
                icon_color: Color::Default,
                title: tr("Downloading the recognition model", "正在下载识别模型").to_string(),
                body: None,
                progress: Some((
                    if total == 0 {
                        0.0
                    } else {
                        (received as f32 / total as f32).clamp(0.0, 1.0)
                    },
                    format!(
                        "{} / {} MB",
                        voice_input::megabytes(received),
                        voice_input::megabytes(total)
                    ),
                )),
                buttons: vec![
                    Button::new("voice-cancel-download", tr("Cancel", "取消"))
                        .style(ButtonStyle::Subtle)
                        .on_click({
                            move |_, _, cx| {
                                voice_input.update(cx, |voice_input, cx| voice_input.cancel(cx))
                            }
                        })
                        .into_any_element(),
                ],
            },
            Phase::Notice(notice) => {
                let action = NoticeAction::of(&notice);
                let mut buttons = vec![
                    Button::new("voice-close", tr("Close", "关闭"))
                        .style(ButtonStyle::Subtle)
                        .on_click({
                            let voice_input = voice_input.clone();
                            move |_, _, cx| {
                                voice_input.update(cx, |voice_input, cx| voice_input.dismiss(cx))
                            }
                        })
                        .into_any_element(),
                ];
                if let Some(action) = action {
                    buttons.push(
                        div()
                            .debug_selector(|| "voice-notice-action".into())
                            .child(
                                Button::new("voice-notice-action", action.label())
                                    .style(ButtonStyle::Filled)
                                    .on_click(move |_, _, cx| action.run(&voice_input, cx)),
                            )
                            .into_any_element(),
                    );
                }
                let microphone = matches!(
                    notice,
                    Notice::NoMicrophone
                        | Notice::MicrophoneNotAllowed
                        | Notice::MicrophoneNotOpened
                );
                Card {
                    icon: if microphone {
                        IconName::MicMute
                    } else {
                        IconName::Warning
                    },
                    icon_color: Color::Warning,
                    title: notice.title().to_string(),
                    body: Some(notice.text()),
                    progress: None,
                    buttons,
                }
            }
            _ => Card {
                icon: IconName::Mic,
                icon_color: Color::Default,
                title: String::new(),
                body: None,
                progress: None,
                buttons: Vec::new(),
            },
        };

        v_flex()
            .id("voice-input-card")
            // SOLO: like the other notification cards, it blocks the mouse, which also
            // cuts it out of the web view's native window.
            .occlude()
            .track_focus(&self.focus_handle)
            .w(px(380.))
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(card.icon)
                            .size(IconSize::Small)
                            .color(card.icon_color),
                    )
                    .child(Label::new(card.title)),
            )
            .children(
                card.body
                    .map(|body| Label::new(body).size(LabelSize::Small).color(Color::Muted)),
            )
            .children(card.progress.map(|(fraction, text)| {
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .h(px(6.))
                            .w_full()
                            .rounded_full()
                            .bg(colors.element_background)
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(fraction))
                                    .rounded_full()
                                    .bg(colors.text_accent),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .child(Label::new(text).size(LabelSize::XSmall).color(Color::Muted))
                            .child(
                                Label::new(tr(
                                    "Listening starts when it is done",
                                    "下载完就开始听",
                                ))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                            ),
                    )
            }))
            .child(h_flex().justify_end().gap_2().children(card.buttons))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{HitboxBehavior, HitboxId, Modifiers, TestAppContext, VisualTestContext, canvas, div};
    use settings::SettingsStore;
    use std::{cell::Cell, rc::Rc};
    use voice_input::test_support::{Decision, Fake, FakeMicrophone, install_fake};

    struct Host {
        surface: Rc<Cell<Option<HitboxId>>>,
        card: Entity<VoiceCard>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let surface = self.surface.clone();
            div()
                .size_full()
                .child(
                    canvas(
                        move |bounds, window, _| {
                            surface.set(Some(
                                window.insert_hitbox(bounds, HitboxBehavior::Normal).id,
                            ));
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .child(
                    div()
                        .absolute()
                        .right_3()
                        .bottom_3()
                        .child(self.card.clone()),
                )
        }
    }

    /// A native child window (the web view) is only cut open where something
    /// blocks the mouse: the card has to.
    #[gpui::test]
    async fn test_voice_card_is_cut_out_of_the_page(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let voice_input = cx.update(|cx| voice_input::test_support::install_saying("hi", cx));
        let surface = Rc::new(Cell::new(None));
        let (_, cx) = cx.add_window_view({
            let surface = surface.clone();
            move |_window, cx| Host {
                surface,
                card: cx.new(|cx| VoiceCard::new(voice_input.clone(), cx)),
            }
        });
        cx.run_until_parked();
        let holes = cx.update(|window, _| {
            window
                .hitbox_occlusion(surface.get().expect("the surface was drawn"))
                .expect("the surface is in the last frame")
                .1
        });
        assert!(
            holes.iter().any(|hole| hole.size.width == gpui::px(380.)),
            "the card is a hole in the page: {holes:?}"
        );
    }

    /// The card after the voice button was clicked on the computer `fake`.
    fn card_on(
        fake: Fake,
        cx: &mut TestAppContext,
    ) -> (Entity<VoiceInput>, &mut VisualTestContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let voice_input = cx.update(|cx| install_fake(fake, cx));
        cx.update(|cx| {
            let origin = voice_input.entity_id();
            voice_input::toggle(
                None,
                || {
                    Some(voice_input::Destination {
                        origin,
                        view: None,
                        deliver: Box::new(|_, _| {}),
                    })
                },
                cx,
            );
        });
        let (_, cx) = cx.add_window_view(|_, cx| VoiceCard::new(voice_input.clone(), cx));
        cx.run_until_parked();
        (voice_input, cx)
    }

    fn click_action(cx: &mut VisualTestContext) {
        let button = cx
            .debug_bounds("voice-notice-action")
            .expect("the card has a second button");
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn notice(voice_input: &Entity<VoiceInput>, cx: &mut VisualTestContext) -> Option<Notice> {
        voice_input.read_with(cx, |voice_input, _| match voice_input.phase() {
            Phase::Notice(notice) => Some(notice.clone()),
            _ => None,
        })
    }

    #[gpui::test]
    async fn test_the_microphone_notices_open_their_settings_page(cx: &mut TestAppContext) {
        for (microphone, expected, page) in [
            (
                FakeMicrophone::Missing,
                Notice::NoMicrophone,
                "ms-settings:sound",
            ),
            (
                FakeMicrophone::NotAllowed,
                Notice::MicrophoneNotAllowed,
                "ms-settings:privacy-microphone",
            ),
            (
                FakeMicrophone::Taken,
                Notice::MicrophoneNotOpened,
                "ms-settings:sound",
            ),
        ] {
            let fake = Fake {
                microphone,
                ..Fake::default()
            };
            let (voice_input, cx) = card_on(fake, cx);
            assert_eq!(notice(&voice_input, cx), Some(expected));
            click_action(cx);
            assert_eq!(cx.opened_url().as_deref(), Some(page));
            assert_eq!(notice(&voice_input, cx), None, "the card is closed");
        }
    }

    #[gpui::test]
    async fn test_a_failed_download_can_be_tried_again(cx: &mut TestAppContext) {
        let fake = Fake {
            model_downloaded: false,
            download_rules: Decision::Allow,
            ..Fake::default()
        };
        let (voice_input, cx) = card_on(fake, cx);
        let Some(Notice::DownloadFailed(reason)) = notice(&voice_input, cx) else {
            panic!("expected the failed download, got {:?}", notice(&voice_input, cx));
        };
        // The title says what failed, so the text doesn't.
        assert!(!reason.contains("识别模型") && !reason.contains("recognition model"));

        let phases = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let phases = phases.clone();
            cx.observe(&voice_input, move |voice_input, cx| {
                phases.borrow_mut().push(voice_input.read(cx).phase().clone())
            })
            .detach();
        });
        click_action(cx);
        assert!(
            phases
                .borrow()
                .iter()
                .any(|phase| matches!(phase, Phase::Downloading { .. })),
            "it downloads again: {phases:?}"
        );
        assert!(matches!(
            notice(&voice_input, cx),
            Some(Notice::DownloadFailed(_))
        ));
    }

    #[test]
    fn test_only_what_can_be_helped_has_a_second_button() {
        assert_eq!(
            NoticeAction::of(&Notice::DownloadBlocked(String::new())),
            None
        );
        assert_eq!(NoticeAction::of(&Notice::Failed(String::new())), None);
        assert_eq!(NoticeAction::of(&Notice::NothingHeard), None);
    }

    #[test]
    fn test_the_download_question_names_both_sources() {
        let model = &voice_input::SENSE_VOICE_SMALL;
        assert_eq!(
            ask_download_text(model, true),
            "SenseVoice Small，253 MB，从 huggingface.co 下载（连不上时改用 hf-mirror.com）。支持中文、英文、日语、韩语、粤语。下载后不联网也能用，声音不会离开这台电脑。"
                .replace("中文、英文、日语、韩语、粤语", model.languages())
        );
        let english = ask_download_text(model, false);
        assert!(
            english.starts_with(
                "SenseVoice Small, 253 MB, from huggingface.co (or hf-mirror.com when it can't be reached). Supports "
            ),
            "{english}"
        );
    }
}
