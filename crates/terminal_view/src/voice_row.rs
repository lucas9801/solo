//! SOLO: where a terminal shows voice input: at the right of its lowest row,
//! the input's or else the agent's usage bar, which turns into the recording.
//! With neither, the recording floats over the terminal.

use gpui::{App, ClickEvent, Context, Hsla, IntoElement, Subscription, Window, canvas};
use ui::{prelude::*, utils::capitalize};
use voice_input::{OriginView, Recording, Shown};

use crate::{TerminalView, agent_install, agent_session::USAGE_BAR_HEIGHT};

/// What the row with the voice button shows of voice input.
#[derive(Clone, Default)]
pub(crate) struct VoiceRow {
    /// `None` when voice input is off.
    pub shown: Option<Shown>,
    /// What the recording goes into, unless that's the input.
    pub target: Option<SharedString>,
    /// How wide the row is, once it was drawn.
    pub width: Option<Pixels>,
    pub narrow: bool,
    /// Where voice input started here shows.
    pub view: Option<OriginView>,
}

impl VoiceRow {
    pub fn is_listening(&self) -> bool {
        self.shown.is_some_and(Shown::is_listening)
    }

    pub fn is_recording(&self) -> bool {
        self.shown.is_some_and(Shown::is_recording)
    }

    /// What the row is drawn on, and the line above it.
    pub fn colors(&self, cx: &App) -> (Hsla, Hsla) {
        let colors = cx.theme().colors();
        if self.is_listening() {
            (
                voice_input::recording_background(colors.terminal_background, cx),
                voice_input::recording_border(cx),
            )
        } else {
            (colors.terminal_background, colors.border_variant)
        }
    }

    /// The recording, if there is one: over the row's whole width, or beside
    /// the input. `taken` is how much of the row's width isn't for it.
    pub fn recording(
        &self,
        fill: bool,
        taken: Rems,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let shown = self.shown.filter(|shown| shown.is_recording())?;
        let recording = Recording {
            target: self.target.clone().filter(|_| fill),
            shortcut: true,
            fill,
            width: self
                .width
                .map(|width| width - taken.to_pixels(window.rem_size())),
            background: self.colors(cx).0,
        }
        .render(shown, window, cx);
        Some(
            h_flex()
                .debug_selector(|| "voice-recording".into())
                .flex_none()
                .when(fill, |this| this.w_full())
                .child(recording)
                .into_any_element(),
        )
    }

    /// The agent's usage bar while it is the one that records.
    pub fn recording_bar(&self, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        // The bar's padding.
        let recording = self.recording(true, rems(1.5), window, cx)?;
        let (background, border) = self.colors(cx);
        Some(
            div()
                .debug_selector(|| "agent-usage-bar".into())
                .w_full()
                .flex_none()
                .px_3()
                .border_t_1()
                .border_color(border)
                .bg(background)
                .child(
                    h_flex()
                        .w_full()
                        .h(USAGE_BAR_HEIGHT)
                        .overflow_hidden()
                        .child(recording),
                )
                .into_any_element(),
        )
    }
}

fn is_narrow(width: Pixels, window: &Window) -> bool {
    width < voice_input::NARROW_TERMINAL.to_pixels(window.rem_size())
}

impl TerminalView {
    /// Draws the terminal again when what it shows of voice input changes.
    /// Its pane is cached, so voice input's own changes don't; and terminals
    /// that don't show a recording aren't drawn with every change of its
    /// volume.
    pub(crate) fn follow_voice_input(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        let voice_input = voice_input::global(cx)?;
        Some(cx.observe_in(&voice_input, window, |this, _, window, cx| {
            let shown = this.voice_shown(window, cx);
            if this.shown_voice != shown {
                this.shown_voice = shown;
                cx.notify();
            }
        }))
    }

    fn voice_shown(&self, window: &Window, cx: &App) -> Option<Shown> {
        if self.read_only {
            return None;
        }
        let terminal = self.terminal.entity_id();
        let input = self
            .input
            .as_ref()
            .map(|input| input.read(cx).editor().entity_id());
        voice_input::shown(
            |origin| origin == terminal || Some(origin) == input,
            window,
            cx,
        )
    }

    pub(crate) fn voice_row(&self, window: &Window, cx: &App) -> VoiceRow {
        if self.read_only {
            return VoiceRow::default();
        }
        VoiceRow {
            shown: self.voice_shown(window, cx),
            target: self.voice_target(cx),
            width: self.row_width,
            narrow: self.width.is_some_and(|width| is_narrow(width, window)),
            view: Some(self.voice_origin_view(window)),
        }
    }

    pub(crate) fn voice_origin_view(&self, window: &Window) -> OriginView {
        OriginView {
            window: window.window_handle(),
            entity: self.self_handle.clone().into(),
            focus_handle: self.focus_handle.clone(),
            shows_recording: true,
        }
    }

    /// "Into Claude's input", when what's being said is pasted into the
    /// program that runs.
    fn voice_target(&self, cx: &App) -> Option<SharedString> {
        let origin = voice_input::global(cx)?.read(cx).origin()?;
        if origin != self.terminal.entity_id() {
            return None;
        }
        let agent = self
            .agent_status()
            .filter(|(_, status)| status.is_running())
            .map(|(name, _)| agent_name(name));
        let running = self
            .terminal
            .read(cx)
            .shell_integration()
            .blocks()
            .last()
            .is_some_and(|block| block.is_running());
        (running || agent.is_some()).then(|| voice_input::goes_into(agent.as_deref()))
    }

    /// The button for the agent's usage bar.
    pub(crate) fn render_voice_button(
        &self,
        voice: &VoiceRow,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let on_click = cx.listener(|this, _: &ClickEvent, window, cx| {
            let destination = this.voice_destination(window);
            voice_input::toggle(None, || Some(destination), cx);
        });
        Some(voice_input::voice_button(
            voice.shown?,
            voice.narrow,
            on_click,
            cx,
        ))
    }

    /// Learns how wide the terminal is, and draws it again when its voice
    /// button then shows something else.
    pub(crate) fn measure_width(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity().downgrade();
        canvas(
            move |bounds, window, cx| {
                let width = bounds.size.width;
                let narrow = is_narrow(width, window);
                let changed = view.update(cx, |this, _| {
                    let before = this.width.replace(width);
                    before.is_some_and(|before| is_narrow(before, window)) != narrow
                });
                if matches!(changed, Ok(true)) {
                    window.defer(cx, move |_, cx| {
                        view.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    /// Learns how wide the rows beside the scrollbar are, and draws the
    /// terminal again when a recording then has more or less room.
    pub(crate) fn measure_rows(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity().downgrade();
        canvas(
            move |bounds, window, cx| {
                let width = bounds.size.width;
                let changed = view.update(cx, |this, _| {
                    this.row_width.replace(width) != Some(width)
                        && this.shown_voice.is_some_and(Shown::is_recording)
                });
                if matches!(changed, Ok(true)) {
                    window.defer(cx, move |_, cx| {
                        view.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .w_full()
        .h_0()
        .flex_none()
    }
}

/// The agent as its row names it: "Claude", "OpenCode".
fn agent_name(command: &str) -> String {
    agent_install::CATALOG
        .iter()
        .map(|agent| agent.name)
        .find(|name| name.eq_ignore_ascii_case(command))
        .map_or_else(|| capitalize(command), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_name() {
        assert_eq!(agent_name("claude"), "Claude");
        assert_eq!(agent_name("codex"), "Codex");
        assert_eq!(agent_name("opencode"), "OpenCode");
        assert_eq!(agent_name("my-agent"), "My-agent");
    }
}
