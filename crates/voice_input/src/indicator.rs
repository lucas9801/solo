//! What shows voice input where it is used: the button, what takes the
//! button's row while it records, and the bar that floats where there is no
//! such row.

use std::time::Duration;

use gpui::{
    App, AvailableSpace, ClickEvent, EntityId, Hsla, KeyBinding, MouseButton, Stateful, Window,
    black, size, white,
};
use ui::{
    CommonAnimationExt as _, Tooltip,
    prelude::*,
    utils::{calculate_contrast_ratio, capitalize},
};
use util::i18n::{is_chinese, tr};

use crate::{HOLD_THRESHOLD, Phase, ToggleVoiceInput, VoiceInput, global, is_enabled};

/// The button of a terminal narrower than this leaves out its shortcut.
pub const NARROW_TERMINAL: Rems = rems(30.);

/// The least contrast a text has with what it is drawn on.
const MIN_TEXT_CONTRAST: f32 = 4.5;

/// How much of the volume each of the level's bars shows, so that they move
/// apart.
const LEVEL_BARS: [f32; 8] = [0.35, 0.65, 1.0, 0.8, 0.5, 0.85, 0.55, 0.3];

/// What one place shows of voice input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shown {
    /// Nothing goes on that was started there.
    Button,
    Downloading {
        percent: u64,
    },
    Listening {
        /// In whole seconds, as it is shown.
        elapsed: Duration,
        level: f32,
        /// The shortcut is held down to talk: letting go ends it.
        held: bool,
    },
    Recognizing,
}

impl Shown {
    pub fn is_listening(self) -> bool {
        matches!(self, Self::Listening { .. })
    }

    /// Whether it takes the button's row.
    pub fn is_recording(self) -> bool {
        matches!(self, Self::Listening { .. } | Self::Recognizing)
    }
}

impl VoiceInput {
    fn shown(&self, window: &Window, cx: &App) -> Shown {
        match self.phase {
            Phase::Idle | Phase::CheckingMicrophone | Phase::AskDownload | Phase::Notice(_) => {
                Shown::Button
            }
            Phase::Downloading { received, total } => Shown::Downloading {
                percent: received
                    .saturating_mul(100)
                    .checked_div(total)
                    .unwrap_or_default()
                    .min(100),
            },
            Phase::Listening { since } => {
                let now = cx.background_executor().now();
                let elapsed = now.saturating_duration_since(since);
                let held = self.trigger_down
                    && self
                        .hotkey
                        .held_for(now)
                        .is_some_and(|held| held >= HOLD_THRESHOLD)
                    // Run from the command palette there is no key to let go.
                    && (window.modifiers().modified() || !shortcut_has_modifiers(cx));
                Shown::Listening {
                    elapsed: Duration::from_secs(elapsed.as_secs()),
                    level: self.level,
                    held,
                }
            }
            Phase::Recognizing => Shown::Recognizing,
        }
    }
}

/// What the place shows that voice input started at when `is_origin` says so.
/// `None` when voice input is off.
pub fn shown(is_origin: impl FnOnce(EntityId) -> bool, window: &Window, cx: &App) -> Option<Shown> {
    if !is_enabled(cx) {
        return None;
    }
    let voice_input = global(cx)?;
    let voice_input = voice_input.read(cx);
    Some(if voice_input.origin().is_some_and(is_origin) {
        voice_input.shown(window, cx)
    } else {
        Shown::Button
    })
}

/// The shortcut of voice input as its button shows it: "Ctrl+Alt+M". `None`
/// when no key runs it.
pub fn shortcut_text(cx: &App) -> Option<String> {
    let os = cx.platform_info().os;
    with_shortcut(cx, |binding| {
        binding
            .keystrokes()
            .iter()
            .map(|keystroke| {
                keystroke
                    .inner()
                    .unparse(os)
                    .split('-')
                    .map(capitalize)
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn shortcut_has_modifiers(cx: &App) -> bool {
    with_shortcut(cx, |binding| {
        binding
            .keystrokes()
            .last()
            .is_some_and(|keystroke| keystroke.modifiers().modified())
    })
    .unwrap_or(false)
}

fn with_shortcut<R>(cx: &App, read: impl FnOnce(&KeyBinding) -> R) -> Option<R> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    keymap
        .bindings_for_action(&ToggleVoiceInput)
        .last()
        .map(read)
}

/// "Into Claude's input", for the agent or other program that is running.
pub fn goes_into(agent: Option<&str>) -> SharedString {
    match agent {
        Some(agent) if is_chinese() => format!("填进 {agent} 的输入框").into(),
        Some(agent) => format!("Into {agent}'s input").into(),
        None => tr("Into the running program", "填进正在运行的程序").into(),
    }
}

/// What the row that records is drawn on, over `background`.
pub fn recording_background(background: Hsla, cx: &App) -> Hsla {
    background.blend(cx.theme().status().error_background)
}

pub fn recording_border(cx: &App) -> Hsla {
    cx.theme().status().error_border
}

/// `color`, made lighter or darker until text in it can be read on
/// `background`.
pub fn readable_on(color: Hsla, background: Hsla) -> Hsla {
    let lighter = calculate_contrast_ratio(white(), background)
        > calculate_contrast_ratio(black(), background);
    let mut readable = background.blend(color);
    while calculate_contrast_ratio(readable, background) < MIN_TEXT_CONTRAST {
        let lightness = if lighter {
            (readable.l + 0.02).min(1.)
        } else {
            (readable.l - 0.02).max(0.)
        };
        if lightness == readable.l {
            break;
        }
        readable.l = lightness;
    }
    readable
}

/// The button that starts voice input, or how much of the model has come
/// while it downloads. `narrow`: without the shortcut, which its tooltip then
/// tells.
pub fn voice_button(
    shown: Shown,
    narrow: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let downloading = match shown {
        Shown::Downloading { percent } => Some(percent),
        _ => None,
    };
    let (icon, text) = match downloading {
        Some(percent) if is_chinese() => (IconName::Download, format!("下载中 {percent}%")),
        Some(percent) => (IconName::Download, format!("Downloading {percent}%")),
        None => (IconName::Mic, tr("Voice", "语音").to_string()),
    };
    let shortcut = shortcut_text(cx).filter(|_| !narrow && downloading.is_none());
    h_flex()
        .id("voice-button")
        .debug_selector(|| "voice-button".into())
        .group("voice-button")
        .flex_none()
        .h(rems_from_px(18_f32))
        .pl(rems_from_px(4_f32))
        .pr(rems_from_px(6_f32))
        .gap(rems_from_px(5_f32))
        .rounded_sm()
        .border_1()
        .border_color(colors.border)
        .bg(colors.element_background)
        .hover(|style| style.bg(colors.element_hover))
        .cursor_pointer()
        // The focus stays where it is.
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .on_click(on_click)
        .when(narrow && downloading.is_none(), |this| {
            this.tooltip(Tooltip::for_action_title(
                tr("Voice input", "语音输入"),
                &ToggleVoiceInput,
            ))
        })
        .child(
            Icon::new(icon)
                .size(IconSize::Custom(rems_from_px(13_f32)))
                .color(Color::Accent),
        )
        .child(
            div()
                .debug_selector(move || match downloading {
                    Some(percent) => format!("voice-downloading-{percent}"),
                    None => "voice-button-text".into(),
                })
                .flex_none()
                .child(small_text(text, colors.text)),
        )
        .when_some(shortcut, |this, shortcut| {
            this.child(
                div()
                    .id("voice-button-shortcut")
                    .debug_selector(|| "voice-button-shortcut".into())
                    .text_ui_sm(cx)
                    .line_height(relative(1.))
                    .whitespace_nowrap()
                    .text_color(colors.text_muted)
                    .group_hover("voice-button", |style| style.text_color(colors.text))
                    .child(shortcut),
            )
        })
        .into_any_element()
}

fn small_text(text: impl Into<SharedString>, color: Hsla) -> Label {
    Label::new(text)
        .untranslated()
        .single_line()
        .size(LabelSize::Small)
        .line_height_style(LineHeightStyle::UiLabel)
        .color(Color::Custom(color))
}

/// What shows while it records, and while it recognizes.
pub struct Recording {
    /// What it goes into (see [`goes_into`]), when that isn't plain to see.
    pub target: Option<SharedString>,
    /// Whether to name the shortcut that ends it.
    pub shortcut: bool,
    /// Takes the whole width, with what ends it at the right.
    pub fill: bool,
    /// How wide it can be. What doesn't fit is left out, the target first.
    pub width: Option<Pixels>,
    /// What it is drawn on.
    pub background: Hsla,
}

/// The parts of a recording that are left out when there is no room.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Extras {
    target: bool,
    shortcut: bool,
    cancel: bool,
}

impl Recording {
    pub fn render(self, shown: Shown, window: &mut Window, cx: &mut App) -> AnyElement {
        let Shown::Listening {
            elapsed,
            level,
            held,
        } = shown
        else {
            return self.render_recognizing(cx);
        };
        let shortcut = shortcut_text(cx).filter(|_| self.shortcut && !held);
        let mut extras = Extras {
            target: self.target.is_some(),
            shortcut: shortcut.is_some(),
            cancel: true,
        };
        let render = |extras: Extras, cx: &App| {
            self.render_listening(
                elapsed,
                level,
                held,
                shortcut.clone().filter(|_| extras.shortcut),
                extras,
                cx,
            )
        };
        if let Some(width) = self.width {
            loop {
                let needed = render(extras, cx)
                    .layout_as_root(
                        size(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
                        window,
                        cx,
                    )
                    .width;
                if needed <= width {
                    break;
                }
                if extras.target {
                    extras.target = false;
                } else if extras.shortcut {
                    extras.shortcut = false;
                } else {
                    extras.cancel = false;
                    break;
                }
            }
        }
        render(extras, cx)
    }

    fn render_listening(
        &self,
        elapsed: Duration,
        level: f32,
        held: bool,
        shortcut: Option<String>,
        extras: Extras,
        cx: &App,
    ) -> AnyElement {
        let error = cx.theme().status().error;
        let text = readable_on(cx.theme().colors().text, self.background);
        let seconds = elapsed.as_secs();
        let volume = (level * 6.0).clamp(0.0, 1.0);
        h_flex()
            .flex_none()
            .when(self.fill, |this| this.w_full())
            .gap(rems_from_px(12_f32))
            .child(
                div()
                    .flex_none()
                    .size(rems_from_px(8_f32))
                    .rounded_full()
                    .bg(error),
            )
            .child(
                Label::new(tr("Listening", "正在听"))
                    .untranslated()
                    .single_line()
                    .line_height_style(LineHeightStyle::UiLabel)
                    .color(Color::Custom(text)),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap(rems_from_px(2_f32))
                    .h(rems_from_px(14_f32))
                    .children(LEVEL_BARS.map(|share| {
                        div()
                            .debug_selector(move || format!("voice-level-{share}"))
                            .w(rems_from_px(2_f32))
                            .h(rems_from_px(3_f32 + 11_f32 * volume * share))
                            .rounded_full()
                            .bg(error)
                    })),
            )
            .child(
                div()
                    .debug_selector(move || format!("voice-time-{seconds}"))
                    .flex_none()
                    .child(
                        small_text(format!("{}:{:02}", seconds / 60, seconds % 60), text)
                            .buffer_font(cx),
                    ),
            )
            .when_some(self.target.clone().filter(|_| extras.target), |this, target| {
                this.child(
                    div()
                        .debug_selector(|| "voice-recording-target".into())
                        .flex_none()
                        .child(small_text(target, text)),
                )
            })
            .when(self.fill, |this| this.child(div().flex_1()))
            .when(extras.cancel, |this| this.child(cancel_button(text)))
            .map(|this| {
                if held {
                    this.child(
                        stop_control().child(small_text(tr("Release to stop", "松开结束"), text)),
                    )
                } else {
                    let background = self.background.blend(recording_border(cx));
                    let text = readable_on(cx.theme().colors().text, background);
                    this.child(
                        stop_control()
                            .h(rems_from_px(18_f32))
                            .pl(rems_from_px(4_f32))
                            .pr(rems_from_px(7_f32))
                            .gap(rems_from_px(4_f32))
                            .rounded_sm()
                            .bg(background)
                            .child(
                                Icon::new(IconName::Stop)
                                    .size(IconSize::Custom(rems_from_px(13_f32)))
                                    .color(Color::Custom(text)),
                            )
                            .child(small_text(tr("Stop", "结束"), text))
                            .when_some(shortcut, |this, shortcut| {
                                this.child(
                                    div()
                                        .debug_selector(|| "voice-stop-shortcut".into())
                                        .child(small_text(shortcut, text)),
                                )
                            }),
                    )
                }
            })
            .into_any_element()
    }

    fn render_recognizing(&self, cx: &App) -> AnyElement {
        let colors = cx.theme().colors();
        h_flex()
            .debug_selector(|| "voice-recognizing".into())
            .flex_none()
            .when(self.fill, |this| this.w_full())
            .gap(rems_from_px(12_f32))
            .child(
                Icon::new(IconName::LoadCircle)
                    .size(IconSize::Small)
                    .color(Color::Accent)
                    .with_keyed_rotate_animation("voice-recognizing", 2),
            )
            .child(
                Label::new(tr("Recognizing…", "正在识别…"))
                    .untranslated()
                    .single_line()
                    .line_height_style(LineHeightStyle::UiLabel),
            )
            .when(self.fill, |this| this.child(div().flex_1()))
            .child(cancel_button(colors.text_muted))
            .into_any_element()
    }
}

/// What ends the recording when it is clicked, without moving the focus.
fn stop_control() -> Stateful<Div> {
    h_flex()
        .id("voice-stop")
        .debug_selector(|| "voice-stop".into())
        .flex_none()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .on_click(|_, _, cx| {
            if let Some(voice_input) = global(cx) {
                voice_input.update(cx, |voice_input, cx| voice_input.finish(cx));
            }
        })
}

fn cancel_button(color: Hsla) -> impl IntoElement {
    div()
        .id("voice-cancel")
        .debug_selector(|| "voice-cancel".into())
        .flex_none()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .on_click(|_, _, cx| {
            if let Some(voice_input) = global(cx) {
                voice_input.update(cx, |voice_input, cx| voice_input.cancel_if_busy(cx));
            }
        })
        .child(small_text(tr("Esc to cancel", "Esc 取消"), color))
}

/// The bar that floats over the bottom of something `width` wide, which it is
/// put in, while voice input records. Nothing shows otherwise.
pub fn floating_bar(
    width: Option<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    if !is_enabled(cx) {
        return None;
    }
    let shown = global(cx)?.read(cx).shown(window, cx);
    if !shown.is_recording() {
        return None;
    }
    let colors = cx.theme().colors();
    let mut background = colors.elevated_surface_background;
    let mut border = colors.border;
    if shown.is_listening() {
        background = recording_background(background, cx);
        border = recording_border(cx);
    }
    // 16px to each side of the bar, and its padding.
    let around = rems_from_px(50_f32).to_pixels(window.rem_size());
    let recording = Recording {
        target: None,
        shortcut: false,
        fill: false,
        width: width.map(|width| width - around),
        background,
    }
    .render(shown, window, cx);
    Some(
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(rems_from_px(16_f32))
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .debug_selector(|| "voice-floating-bar".into())
                    // Cuts it out of the web view's native window, too.
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .flex_none()
                    .h(rems_from_px(32_f32))
                    .pl(rems_from_px(12_f32))
                    .pr(rems_from_px(6_f32))
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .bg(background)
                    .shadow_md()
                    .child(recording),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use gpui::{Context, Modifiers, NoAction, Render, TestAppContext, VisualTestContext, rgba};
    use settings::SettingsStore;

    use super::*;
    use crate::{Destination, test_support::install_saying};

    struct Host {
        width: Pixels,
        draw: fn(Pixels, &mut Window, &mut App) -> AnyElement,
    }

    impl Render for Host {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(self.width)
                .child((self.draw)(self.width, window, cx))
        }
    }

    fn host(
        draw: fn(Pixels, &mut Window, &mut App) -> AnyElement,
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<Host>, &mut VisualTestContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            install_saying("hello", cx);
            cx.bind_keys([KeyBinding::new("ctrl-alt-m", ToggleVoiceInput, None)]);
        });
        cx.add_window_view(|_, _| Host {
            width: px(900.),
            draw,
        })
    }

    #[gpui::test]
    fn test_the_button_names_the_shortcut_that_is_bound(cx: &mut TestAppContext) {
        let (_, cx) = host(
            |_, _, cx| voice_button(Shown::Button, false, |_, _, _| {}, cx),
            cx,
        );
        cx.run_until_parked();
        let text = |cx: &mut VisualTestContext| cx.update(|_, cx| shortcut_text(cx));
        assert_eq!(text(cx).as_deref(), Some("Ctrl+Alt+M"));
        assert!(cx.debug_bounds("voice-button-shortcut").is_some());

        cx.update(|_, cx| cx.bind_keys([KeyBinding::new("f9", ToggleVoiceInput, None)]));
        cx.run_until_parked();
        assert_eq!(text(cx).as_deref(), Some("F9"));

        // Bound to nothing, only the name is left.
        cx.update(|_, cx| {
            cx.bind_keys([
                KeyBinding::new("f9", NoAction, None),
                KeyBinding::new("ctrl-alt-m", NoAction, None),
            ])
        });
        cx.run_until_parked();
        assert_eq!(text(cx), None);
        assert!(cx.debug_bounds("voice-button").is_some());
        assert!(cx.debug_bounds("voice-button-shortcut").is_none());
    }

    #[gpui::test]
    fn test_what_is_left_out_first_when_there_is_no_room(cx: &mut TestAppContext) {
        let (view, cx) = host(
            |width, window, cx| {
                Recording {
                    target: Some(goes_into(Some("Claude"))),
                    shortcut: true,
                    fill: true,
                    width: Some(width),
                    background: gpui::black(),
                }
                .render(
                    Shown::Listening {
                        elapsed: Duration::from_secs(7),
                        level: 0.1,
                        held: false,
                    },
                    window,
                    cx,
                )
            },
            cx,
        );
        let mut seen = Vec::new();
        for width in (4..100).rev().map(|step| px(step as f32 * 20.)) {
            view.update(cx, |view, cx| {
                view.width = width;
                cx.notify();
            });
            cx.run_until_parked();
            let shows = [
                "voice-recording-target",
                "voice-stop-shortcut",
                "voice-cancel",
            ]
            .map(|part| cx.debug_bounds(part).is_some());
            let stop = cx.debug_bounds("voice-stop").expect("it can be stopped");
            if shows != [false; 3] {
                let end = width + px(1.);
                assert!(stop.right() <= end, "{shows:?} at {width:?}: {stop:?}");
            }
            if seen.last() != Some(&shows) {
                seen.push(shows);
            }
        }
        assert_eq!(
            seen,
            [
                [true, true, true],
                [false, true, true],
                [false, false, true],
                [false, false, false],
            ]
        );
    }

    #[gpui::test]
    fn test_what_shows_where_it_started_and_elsewhere(cx: &mut TestAppContext) {
        let (view, cx) = host(
            |_, _, cx| voice_button(Shown::Button, true, |_, _, _| {}, cx),
            cx,
        );
        let voice_input = cx
            .update(|_, cx| global(cx))
            .expect("voice input is installed");
        let origin = view.entity_id();
        let now = cx.executor().now();
        voice_input.update(cx, |voice_input, cx| {
            let destination = Destination {
                origin,
                view: None,
                deliver: Box::new(|_, _| {}),
            };
            voice_input.press(now, Some("m".to_string()), || Some(destination), cx)
        });
        cx.run_until_parked();
        let here = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| shown(|entity| entity == origin, window, cx))
        };
        assert_eq!(
            here(cx),
            Some(Shown::Listening {
                elapsed: Duration::ZERO,
                level: 0.0,
                held: false
            })
        );
        assert_eq!(
            cx.update(|window, cx| shown(|entity| entity != origin, window, cx)),
            Some(Shown::Button)
        );

        // Held long enough, letting go ends it, as long as it is held.
        cx.executor().advance_clock(HOLD_THRESHOLD);
        cx.run_until_parked();
        cx.update(|window, _| window.set_modifiers(Modifiers::control()));
        assert!(matches!(
            here(cx),
            Some(Shown::Listening { held: true, .. })
        ));
        cx.update(|window, _| window.set_modifiers(Modifiers::none()));
        assert!(matches!(
            here(cx),
            Some(Shown::Listening { held: false, .. })
        ));

        voice_input.update(cx, |voice_input, _| {
            voice_input.phase = Phase::Downloading {
                received: 1,
                total: 4,
            }
        });
        assert_eq!(here(cx), Some(Shown::Downloading { percent: 25 }));
    }

    #[test]
    fn test_what_is_said_while_recording_can_be_read_in_every_theme() {
        // The terminal's background, the text, and the error's background and
        // border of the themes that come with Solo.
        for (theme, background, text, error_background, error_border) in [
            ("Ayu Dark", 0x0d1016ff, 0xbfbdb6ff, 0x48161bff, 0x66272dff),
            ("Ayu Light", 0xfcfcfcff, 0x5c6166ff, 0xffe3e1ff, 0xffcdcaff),
            ("Ayu Mirage", 0x242835ff, 0xcccac2ff, 0x481a1bff, 0x662e2dff),
            ("Gruvbox Dark", 0x282828ff, 0xfbf1c7ff, 0x590a0fff, 0x771617ff),
            ("Gruvbox Light", 0xfbf1c7ff, 0x282828ff, 0xf4d1c9ff, 0xe8ac9eff),
            ("One Dark", 0x282c34ff, 0xdce0e5ff, 0xd072771a, 0x4c2b2cff),
            ("One Light", 0xfafafaff, 0x242529ff, 0xfbdfd9ff, 0xf6c6bdff),
            ("Solo Dark", 0x17191eff, 0xe3e5e8ff, 0xd072771a, 0x4c2b2cff),
        ] {
            let color = |color: u32| Hsla::from(rgba(color));
            let row = color(background).blend(color(error_background));
            let button = row.blend(color(error_border));
            for background in [row, button] {
                let text = readable_on(color(text), background);
                let contrast = calculate_contrast_ratio(text, background);
                assert!(contrast >= MIN_TEXT_CONTRAST, "{theme}: {contrast}");
            }
        }
    }
}
