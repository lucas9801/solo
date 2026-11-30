//! Looking at a screenshot of a page in Solo and drawing on it: framing an
//! area, then boxes, pen strokes, arrows and text, a note, and sending the
//! result to an agent. The picture is shown as an image: nothing is drawn in
//! the web page itself.

use std::{cell::Cell, path::PathBuf, rc::Rc, sync::Arc};

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{
    AnyElement, App, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, PathBuilder, Pixels,
    Point, Render, RenderImage, ScrollEvent, SharedString, StyledImage as _, Subscription, Window,
    actions, canvas, div, img, point, prelude::*, px,
};
use ui::{ButtonStyle, IconButton, IconName, IconSize, Label, LabelSize, Tooltip, prelude::*};
use util::{ResultExt as _, i18n::tr};

use crate::screenshot::{
    Annotation, PixelRect, arrow_head, crop_png, draw_annotations, framed_rect, label_size,
    new_shot_path, png_size, shot_stamp, shots_dir, stroke_width, text_size,
};

actions!(
    browser,
    [
        /// Takes back the last mark on the screenshot.
        UndoShotMark,
    ]
);

/// The picture is never shown larger than this many times its size, so a
/// small area does not turn into a blur.
const MAX_ZOOM: f32 = 2.;

/// Pictures with a side longer than this are shown scaled down, to fit in the
/// graphics memory; the marks and the saved file keep the full size.
const MAX_DISPLAY_SIDE: u32 = 4096;

pub enum ShotEvent {
    Send {
        path: PathBuf,
        note: String,
        choose_terminal: bool,
    },
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Rect,
    Pen,
    Arrow,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Dragging out the area to keep.
    Framing,
    Marking,
}

/// A screenshot ready to be shown: its PNG, its size in pixels, and the image
/// the window draws.
pub struct ShotPicture {
    png: Vec<u8>,
    size: (u32, u32),
    display: Arc<RenderImage>,
}

impl ShotPicture {
    /// Decodes `png` for showing. Slow for a tall page: not for the main thread.
    pub fn from_png(png: Vec<u8>) -> Result<Self> {
        let size = png_size(&png)?;
        let mut shown = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .context("reading the screenshot")?
            .to_rgba8();
        let longest = size.0.max(size.1);
        if longest > MAX_DISPLAY_SIDE {
            let factor = MAX_DISPLAY_SIDE as f32 / longest as f32;
            shown = image::imageops::resize(
                &shown,
                ((size.0 as f32 * factor).round() as u32).max(1),
                ((size.1 as f32 * factor).round() as u32).max(1),
                image::imageops::FilterType::Triangle,
            );
        }
        // The window draws blue, green, red.
        for pixel in shown.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let display = Arc::new(RenderImage::new(vec![image::Frame::new(shown)]));
        Ok(Self { png, size, display })
    }
}

struct TextInput {
    at: (f32, f32),
    editor: Entity<Editor>,
}

pub struct ShotEditor {
    focus_handle: FocusHandle,
    phase: Phase,
    picture: ShotPicture,
    tool: Tool,
    marks: Vec<Annotation>,
    /// The mark being drawn with the mouse down.
    draft: Option<Annotation>,
    /// The corners of the area being framed.
    frame: Option<((f32, f32), (f32, f32))>,
    text_input: Option<TextInput>,
    note_editor: Entity<Editor>,
    /// How far a picture taller than the window is scrolled, in window pixels.
    scroll: f32,
    /// Where the saved picture goes.
    directory: PathBuf,
    /// Where the picture has room, as the last frame laid it out.
    area: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Saving the picture, or cropping it.
    busy: bool,
    error: Option<SharedString>,
    mark_color: Hsla,
    _release: Subscription,
}

impl EventEmitter<ShotEvent> for ShotEditor {}

impl Focusable for ShotEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ShotEditor {
    pub fn new(
        picture: ShotPicture,
        framing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        // The window keeps the picture it drew until told to let go: the editor
        // can go away with its tab while it is open.
        let release =
            window.observe_release(&cx.entity(), cx, |this, window, _| this.release(window));
        let note_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(
                tr("What should the agent look at?", "想让 agent 看什么？"),
                window,
                cx,
            );
            editor
        });
        Self {
            focus_handle,
            phase: if framing {
                Phase::Framing
            } else {
                Phase::Marking
            },
            picture,
            tool: Tool::Rect,
            marks: Vec::new(),
            draft: None,
            frame: None,
            text_input: None,
            note_editor,
            scroll: 0.,
            directory: shots_dir(),
            area: Rc::new(Cell::new(None)),
            busy: false,
            error: None,
            mark_color: cx.theme().status().error,
            _release: release,
        }
    }

    fn mark_rgb(&self) -> [u8; 3] {
        let color = gpui::Rgba::from(self.mark_color);
        let byte = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
        [byte(color.r), byte(color.g), byte(color.b)]
    }

    /// Where the picture is, inside the area it has room in.
    fn fit(&self) -> Option<FitRect> {
        let area = self.area.get()?;
        Some(fit_rect(
            f32::from(area.size.width),
            f32::from(area.size.height),
            self.picture.size.0 as f32,
            self.picture.size.1 as f32,
            self.scroll,
        ))
    }

    /// The point of the picture under a window position, kept on the picture.
    fn picture_point(&self, position: Point<Pixels>) -> Option<(f32, f32)> {
        let area = self.area.get()?;
        let fit = self.fit()?;
        let x = (f32::from(position.x - area.origin.x) - fit.x) / fit.scale;
        let y = (f32::from(position.y - area.origin.y) - fit.y) / fit.scale;
        Some((
            x.clamp(0., self.picture.size.0 as f32),
            y.clamp(0., self.picture.size.1 as f32),
        ))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.commit_text(window, cx);
        let Some(position) = self.picture_point(event.position) else {
            return;
        };
        match self.phase {
            Phase::Framing => self.frame = Some((position, position)),
            Phase::Marking => match self.tool {
                Tool::Rect => {
                    self.draft = Some(Annotation::Rect {
                        from: position,
                        to: position,
                    })
                }
                Tool::Pen => {
                    self.draft = Some(Annotation::Pen {
                        points: vec![position],
                    })
                }
                Tool::Arrow => {
                    self.draft = Some(Annotation::Arrow {
                        from: position,
                        to: position,
                    })
                }
                Tool::Text => self.open_text_input(position, window, cx),
            },
        }
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(position) = self.picture_point(event.position) else {
            return;
        };
        if let Some((_, to)) = &mut self.frame {
            *to = position;
        }
        match &mut self.draft {
            Some(Annotation::Rect { to, .. } | Annotation::Arrow { to, .. }) => *to = position,
            Some(Annotation::Pen { points }) => {
                let far_enough = points
                    .last()
                    .is_none_or(|last| (last.0 - position.0).hypot(last.1 - position.1) >= 1.5);
                if far_enough {
                    points.push(position);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(fit) = self.fit() else {
            return;
        };
        let delta = event.delta.pixel_delta(px(20.));
        let scroll = (self.scroll - f32::from(delta.y)).clamp(0., fit.overflow);
        if scroll != self.scroll {
            self.scroll = scroll;
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(position) = self.picture_point(event.position) {
            if let Some((_, to)) = &mut self.frame {
                *to = position;
            }
        }
        if let Some((from, to)) = self.frame.take() {
            let (width, height) = self.picture.size;
            if let Some(rect) = framed_rect(from, to, width, height) {
                self.crop_to(rect, window, cx);
            }
        }
        if let Some(mark) = self.draft.take()
            && is_worth_keeping(&mark)
        {
            self.marks.push(mark);
        }
        cx.notify();
    }

    fn crop_to(&mut self, rect: PixelRect, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        let png = self.picture.png.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { ShotPicture::from_png(crop_png(&png, rect)?) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(picture) => {
                        let old = std::mem::replace(&mut this.picture, picture);
                        window.drop_image(old.display).log_err();
                        this.scroll = 0.;
                        this.phase = Phase::Marking;
                    }
                    Err(error) => {
                        log::warn!("cropping the screenshot: {error:#}");
                        this.error = Some(
                            format!("{} {error:#}", tr("Could not crop:", "无法裁剪：")).into(),
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_text_input(&mut self, at: (f32, f32), window: &mut Window, cx: &mut Context<Self>) {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(tr("Text", "文字"), window, cx);
            editor
        });
        // After the click is over: pressing the mouse also gives the focus to
        // the picture's own handle, and would take it back from the text box.
        let focus = editor.focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&focus, cx));
        self.text_input = Some(TextInput { at, editor });
    }

    /// Turns the label being typed into a mark, if anything was typed.
    fn commit_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.text_input.take() else {
            return;
        };
        let text = input.editor.read(cx).text(cx).trim().to_string();
        if !text.is_empty() {
            self.marks.push(Annotation::Text { at: input.at, text });
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn cancel_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.text_input.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.text_input.is_some() {
            self.cancel_text(window, cx);
        } else {
            cx.emit(ShotEvent::Cancel);
        }
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        self.marks.pop();
        cx.notify();
    }

    fn select_tool(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_text(window, cx);
        self.tool = tool;
        cx.notify();
    }

    /// Draws the marks on the picture, saves it, and tells the owner.
    fn send(&mut self, choose_terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.phase != Phase::Marking {
            return;
        }
        self.commit_text(window, cx);
        self.busy = true;
        self.error = None;
        let png = self.picture.png.clone();
        let marks = self.marks.clone();
        let color = self.mark_rgb();
        let directory = self.directory.clone();
        let note = self.note_editor.read(cx).text(cx).trim().to_string();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    let bytes = draw_annotations(&png, &marks, color)?;
                    std::fs::create_dir_all(&directory)
                        .with_context(|| format!("creating {}", directory.display()))?;
                    let path = new_shot_path(&directory, &shot_stamp());
                    std::fs::write(&path, bytes)
                        .with_context(|| format!("writing {}", path.display()))?;
                    anyhow::Ok(path)
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match saved {
                    Ok(path) => cx.emit(ShotEvent::Send {
                        path,
                        note,
                        choose_terminal,
                    }),
                    Err(error) => {
                        log::warn!("saving the screenshot: {error:#}");
                        this.error = Some(
                            format!("{} {error:#}", tr("Could not save:", "无法保存：")).into(),
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Saves the picture in `directory` instead of the shots folder.
    #[cfg(test)]
    fn save_in(&mut self, directory: PathBuf) {
        self.directory = directory;
    }

    /// Frees the picture the window holds on to.
    pub fn release(&self, window: &mut Window) {
        window.drop_image(self.picture.display.clone()).log_err();
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let tool_button = |id: &'static str,
                           icon: IconName,
                           tool: Tool,
                           label: &'static str,
                           this: &Self,
                           cx: &mut Context<Self>| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .toggle_state(this.tool == tool)
                .tooltip(Tooltip::text(label))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.select_tool(tool, window, cx)),
                )
        };
        let marking = self.phase == Phase::Marking;
        h_flex()
            .h(px(36.))
            .px_2()
            .gap_1()
            .flex_none()
            .border_b_1()
            .border_color(colors.border_variant)
            .bg(colors.toolbar_background)
            .child(
                div().mx_1p5().child(
                    Label::new(if marking {
                        tr("Annotate screenshot", "标注截图")
                    } else {
                        tr(
                            "Drag over the page to frame an area",
                            "在页面上拖出要截的区域",
                        )
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                ),
            )
            .when(marking, |this| {
                this.child(tool_button(
                    "shot-tool-rect",
                    IconName::SquareDot,
                    Tool::Rect,
                    tr("Box", "方框"),
                    self,
                    cx,
                ))
                .child(tool_button(
                    "shot-tool-pen",
                    IconName::Pencil,
                    Tool::Pen,
                    tr("Pen", "画笔"),
                    self,
                    cx,
                ))
                .child(tool_button(
                    "shot-tool-arrow",
                    IconName::ArrowUpRight,
                    Tool::Arrow,
                    tr("Arrow", "箭头"),
                    self,
                    cx,
                ))
                .child(tool_button(
                    "shot-tool-text",
                    IconName::TextSnippet,
                    Tool::Text,
                    tr("Text", "文字"),
                    self,
                    cx,
                ))
                .child(
                    IconButton::new("shot-undo", IconName::Undo)
                        .icon_size(IconSize::Small)
                        .disabled(self.marks.is_empty())
                        .tooltip(Tooltip::text(tr("Undo", "撤销")))
                        .on_click(cx.listener(|this, _, _, cx| this.undo(cx))),
                )
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(div().flex_1())
            .child(
                Button::new("shot-cancel", tr("Cancel", "取消"))
                    .style(ButtonStyle::Outlined)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ShotEvent::Cancel))),
            )
            .when(marking, |this| {
                this.child(
                    h_flex()
                        .child(
                            Button::new("shot-send", tr("Send to Agent", "发给 agent"))
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .disabled(self.busy)
                                .tooltip(Tooltip::text(tr(
                                    "Paste the picture and note into the agent used last",
                                    "把图片和说明粘贴到最近用过的 agent 的输入里",
                                )))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.send(false, window, cx)),
                                ),
                        )
                        .child(
                            IconButton::new("shot-send-choose", IconName::ChevronDown)
                                .icon_size(IconSize::Small)
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .disabled(self.busy)
                                .tooltip(Tooltip::text(tr("Choose an agent…", "选择 agent…")))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.send(true, window, cx)),
                                ),
                        ),
                )
            })
    }

    fn render_note(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        h_flex()
            .px_2p5()
            .py_2()
            .gap_2()
            .flex_none()
            .border_t_1()
            .border_color(colors.border_variant)
            .child(
                Label::new(tr("Note", "说明"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.editor_background)
                    .key_context("ShotNote")
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        this.send(false, window, cx)
                    }))
                    .on_action(cx.listener(|_, _: &editor::actions::Cancel, _, cx| {
                        cx.emit(ShotEvent::Cancel)
                    }))
                    .child(self.note_editor.clone()),
            )
    }

    fn render_marks(&self, fit: FitRect, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors();
        let width = self.picture.size.0;
        let stroke = stroke_width(width) * fit.scale;
        let font_size = text_size(width);
        let color = self.mark_color;
        let mut elements = Vec::new();
        let mut lines = Vec::new();
        for mark in self.marks.iter().chain(self.draft.iter()) {
            match mark {
                Annotation::Text { at, text } => {
                    let (label_width, label_height) = label_size(text, font_size);
                    elements.push(
                        div()
                            .absolute()
                            .left(px(at.0 * fit.scale))
                            .top(px(at.1 * fit.scale))
                            .w(px(label_width * fit.scale))
                            .h(px(label_height * fit.scale))
                            .flex()
                            .items_center()
                            .px(px(font_size * 0.4 * fit.scale))
                            .rounded(px(font_size * 0.25 * fit.scale))
                            .bg(color)
                            .text_color(gpui::white())
                            .text_size(px(font_size * fit.scale))
                            .whitespace_nowrap()
                            .child(text.clone())
                            .into_any_element(),
                    );
                }
                Annotation::Rect { .. } | Annotation::Pen { .. } | Annotation::Arrow { .. } => {
                    lines.push(mark.clone())
                }
            }
        }
        if !lines.is_empty() {
            let scale = fit.scale;
            let head_length = stroke_width(width) * 5.;
            // At the picture's corner: an absolute child with no place of its own
            // would go where the layout leaves it, below the picture.
            elements.push(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .debug_selector(|| "shot-marks".into())
                    .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let to_window = |(x, y): (f32, f32)| {
                            point(
                                bounds.origin.x + px(x * scale),
                                bounds.origin.y + px(y * scale),
                            )
                        };
                        for mark in &lines {
                            let mut line = PathBuilder::stroke(px(stroke));
                            match mark {
                                Annotation::Pen { points } if points.len() > 1 => {
                                    line.move_to(to_window(points[0]));
                                    for position in &points[1..] {
                                        line.line_to(to_window(*position));
                                    }
                                }
                                Annotation::Rect { from, to } => {
                                    line.move_to(to_window((from.0, from.1)));
                                    line.line_to(to_window((to.0, from.1)));
                                    line.line_to(to_window((to.0, to.1)));
                                    line.line_to(to_window((from.0, to.1)));
                                    line.close();
                                }
                                Annotation::Arrow { from, to } => {
                                    line.move_to(to_window(*from));
                                    line.line_to(to_window(*to));
                                    let (left, right) = arrow_head(*from, *to, head_length);
                                    let mut head = PathBuilder::fill();
                                    head.move_to(to_window(*to));
                                    head.line_to(to_window(left));
                                    head.line_to(to_window(right));
                                    head.close();
                                    if let Some(path) = head.build().log_err() {
                                        window.paint_path(path, color);
                                    }
                                }
                                _ => continue,
                            }
                            if let Some(path) = line.build().log_err() {
                                window.paint_path(path, color);
                            }
                        }
                    },
                )
                .size_full(),
                    )
                    .into_any_element(),
            );
        }
        if let Some((from, to)) = self.frame {
            elements.push(
                div()
                    .absolute()
                    .left(px(from.0.min(to.0) * fit.scale))
                    .top(px(from.1.min(to.1) * fit.scale))
                    .w(px((from.0 - to.0).abs() * fit.scale))
                    .h(px((from.1 - to.1).abs() * fit.scale))
                    .border_1()
                    .border_color(colors.border_focused)
                    .bg(colors.element_selection_background)
                    .into_any_element(),
            );
        }
        if let Some(input) = &self.text_input {
            elements.push(
                div()
                    .absolute()
                    .left(px(input.at.0 * fit.scale))
                    .top(px(input.at.1 * fit.scale))
                    .w(px(220.))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(color)
                    .bg(colors.editor_background)
                    .key_context("ShotTextInput")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        this.commit_text(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                        this.cancel_text(window, cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                            this.cancel_text(window, cx)
                        }),
                    )
                    .child(input.editor.clone())
                    .into_any_element(),
            );
        }
        elements
    }
}

/// A box that is only a click, or an arrow that goes nowhere, is not a mark.
fn is_worth_keeping(mark: &Annotation) -> bool {
    match mark {
        Annotation::Rect { from, to } => (from.0 - to.0).abs() >= 4. && (from.1 - to.1).abs() >= 4.,
        Annotation::Arrow { from, to } => (from.0 - to.0).hypot(from.1 - to.1) >= 8.,
        Annotation::Pen { points } => points.len() > 1,
        Annotation::Text { text, .. } => !text.trim().is_empty(),
    }
}

/// Where a picture goes inside an area: scaled to fit and centered.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FitRect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// Window pixels per picture pixel.
    scale: f32,
    /// How far the picture can be scrolled: it is taller than the area.
    overflow: f32,
}

/// A picture more than this many times taller than wide (a whole page) is fitted
/// to the area's width and scrolled, not shrunk until it is unreadable.
const TALL_PICTURE: f32 = 1.6;

fn fit_rect(area_width: f32, area_height: f32, width: f32, height: f32, scroll: f32) -> FitRect {
    let tall = width > 0. && height / width > TALL_PICTURE;
    let scale = if width <= 0. || height <= 0. {
        1.
    } else if tall {
        (area_width / width).min(MAX_ZOOM)
    } else {
        (area_width / width).min(area_height / height).min(MAX_ZOOM)
    }
    .max(0.01);
    let (shown_width, shown_height) = (width * scale, height * scale);
    let overflow = (shown_height - area_height).max(0.);
    FitRect {
        x: ((area_width - shown_width) / 2.).max(0.),
        y: if overflow > 0. {
            -scroll.clamp(0., overflow)
        } else {
            (area_height - shown_height) / 2.
        },
        width: shown_width,
        height: shown_height,
        scale,
        overflow,
    }
}

impl Render for ShotEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let area = self.area.clone();
        let entity_id = cx.entity_id();
        let fit = self.fit();
        let marks = fit
            .map(|fit| self.render_marks(fit, cx))
            .unwrap_or_default();
        let display = self.picture.display.clone();
        let framing = self.phase == Phase::Framing;

        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .key_context("ShotEditor")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &UndoShotMark, _, cx| this.undo(cx)))
            .bg(colors.editor_background)
            .child(self.render_bar(cx))
            .child(
                div()
                    .id("shot-area")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .bg(colors.panel_background)
                    .cursor_crosshair()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_scroll(cx.listener(Self::on_scroll))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                if area.get() != Some(bounds) {
                                    area.set(Some(bounds));
                                    cx.notify(entity_id);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .when_some(fit, |this, fit| {
                        this.child(
                            div()
                                .absolute()
                                .left(px(fit.x))
                                .top(px(fit.y))
                                .w(px(fit.width))
                                .h(px(fit.height))
                                .when(framing, |this| this.opacity(0.85))
                                .child(img(display).size_full().object_fit(ObjectFit::Fill))
                                .children(marks),
                        )
                    }),
            )
            .when(!framing, |this| this.child(self.render_note(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_fitted_and_centered() {
        // A wide picture in a tall area: full width, centered vertically.
        let fit = fit_rect(400., 600., 800., 400., 0.);
        assert_eq!(fit.scale, 0.5);
        assert_eq!((fit.x, fit.width, fit.height), (0., 400., 200.));
        assert_eq!(fit.y, 200.);

        // A small picture is not blown up past the zoom limit.
        let fit = fit_rect(1000., 1000., 100., 50., 0.);
        assert_eq!(fit.scale, MAX_ZOOM);
        assert_eq!((fit.width, fit.height), (200., 100.));
        assert_eq!((fit.x, fit.y), (400., 450.));
    }

    #[test]
    fn a_whole_page_is_fitted_to_the_width_and_scrolls() {
        // 400 x 6000 in a 800 x 600 area: not shrunk to 0.1, but shown 2x wide.
        let fit = fit_rect(800., 600., 400., 6000., 0.);
        assert_eq!(fit.scale, MAX_ZOOM);
        assert_eq!((fit.x, fit.y), (0., 0.));
        assert_eq!(fit.height, 12000.);
        assert_eq!(fit.overflow, 11400.);
        // Scrolled: the picture moves up, never past either end.
        assert_eq!(fit_rect(800., 600., 400., 6000., 1000.).y, -1000.);
        assert_eq!(fit_rect(800., 600., 400., 6000., 1e9).y, -11400.);
        assert_eq!(fit_rect(800., 600., 400., 6000., -5.).y, 0.);
        // A picture that fits is not scrolled.
        assert_eq!(fit_rect(800., 600., 400., 300., 100.).overflow, 0.);
    }

    #[test]
    fn clicks_and_slivers_are_not_marks() {
        assert!(!is_worth_keeping(&Annotation::Rect {
            from: (10., 10.),
            to: (12., 90.)
        }));
        assert!(is_worth_keeping(&Annotation::Rect {
            from: (10., 10.),
            to: (50., 90.)
        }));
        assert!(!is_worth_keeping(&Annotation::Arrow {
            from: (10., 10.),
            to: (12., 12.)
        }));
        assert!(!is_worth_keeping(&Annotation::Pen {
            points: vec![(1., 1.)]
        }));
        assert!(is_worth_keeping(&Annotation::Pen {
            points: vec![(1., 1.), (9., 9.)]
        }));
    }

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use settings::SettingsStore;
    use std::cell::RefCell;

    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([255, 255, 255, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        bytes
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
    }

    type Sent = Rc<RefCell<Vec<(PathBuf, String, bool)>>>;

    /// An editor over a white picture, saving into a temporary folder, with
    /// what it sends collected.
    fn open_editor(
        cx: &mut TestAppContext,
        framing: bool,
    ) -> (
        Entity<ShotEditor>,
        Sent,
        tempfile::TempDir,
        &mut VisualTestContext,
    ) {
        init_test(cx);
        let picture = ShotPicture::from_png(solid_png(400, 300)).unwrap();
        let (editor, cx) =
            cx.add_window_view(|window, cx| ShotEditor::new(picture, framing, window, cx));
        let directory = tempfile::tempdir().unwrap();
        editor.update(cx, |editor, _| {
            editor.save_in(directory.path().to_path_buf())
        });
        let sent: Sent = Rc::default();
        let sink = sent.clone();
        cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &ShotEvent, _| {
                if let ShotEvent::Send {
                    path,
                    note,
                    choose_terminal,
                } = event
                {
                    sink.borrow_mut()
                        .push((path.clone(), note.clone(), *choose_terminal));
                }
            })
            .detach();
        });
        draw(cx);
        (editor, sent, directory, cx)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        // The first frame tells the editor where it is; the second one uses it.
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// The window position of a point of the picture.
    fn window_point(
        editor: &Entity<ShotEditor>,
        cx: &mut VisualTestContext,
        at: (f32, f32),
    ) -> Point<Pixels> {
        editor.read_with(cx, |editor, _| {
            let area = editor.area.get().expect("the editor was drawn");
            let fit = editor.fit().expect("the picture has a place");
            point(
                area.origin.x + px(fit.x + at.0 * fit.scale),
                area.origin.y + px(fit.y + at.1 * fit.scale),
            )
        })
    }

    fn drag(
        editor: &Entity<ShotEditor>,
        cx: &mut VisualTestContext,
        from: (f32, f32),
        to: (f32, f32),
    ) {
        let (start, end) = (window_point(editor, cx, from), window_point(editor, cx, to));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    }

    fn pixel(png: &std::path::Path, x: u32, y: u32) -> [u8; 3] {
        let image = image::open(png).unwrap().to_rgba8();
        let [red, green, blue, _] = image.get_pixel(x, y).0;
        [red, green, blue]
    }

    #[gpui::test]
    async fn marks_drawn_with_the_mouse_are_in_the_saved_picture(cx: &mut TestAppContext) {
        let (editor, sent, _directory, cx) = open_editor(cx, false);
        let color = editor.read_with(cx, |editor, _| editor.mark_rgb());

        // A box with the default tool.
        drag(&editor, cx, (100., 80.), (300., 220.));
        // An arrow.
        editor.update_in(cx, |editor, window, cx| {
            editor.select_tool(Tool::Arrow, window, cx)
        });
        drag(&editor, cx, (40., 270.), (360., 270.));
        // A pen stroke.
        editor.update_in(cx, |editor, window, cx| {
            editor.select_tool(Tool::Pen, window, cx)
        });
        drag(&editor, cx, (20., 20.), (80., 20.));
        assert_eq!(editor.read_with(cx, |editor, _| editor.marks.len()), 3);

        // Undo takes the pen stroke back.
        editor.update(cx, |editor, cx| editor.undo(cx));
        assert_eq!(editor.read_with(cx, |editor, _| editor.marks.len()), 2);

        editor.update_in(cx, |editor, window, cx| {
            editor.note_editor.update(cx, |note, cx| {
                note.set_text("the add button is hard to see", window, cx)
            });
            editor.send(false, window, cx)
        });
        cx.run_until_parked();
        let sent = sent.borrow();
        assert_eq!(sent.len(), 1, "one send");
        let (path, note, choose_terminal) = &sent[0];
        assert_eq!(note, "the add button is hard to see");
        assert!(!choose_terminal);
        assert_eq!(pixel(path, 100, 150), color, "the box's left edge");
        assert_eq!(pixel(path, 200, 220), color, "the box's bottom edge");
        assert_eq!(pixel(path, 200, 150), [255, 255, 255], "inside the box");
        assert_eq!(pixel(path, 200, 270), color, "the arrow");
        assert_eq!(pixel(path, 50, 20), [255, 255, 255], "the undone stroke");
    }

    #[gpui::test]
    async fn marks_far_down_a_long_page_land_where_they_were_drawn(cx: &mut TestAppContext) {
        init_test(cx);
        let picture = ShotPicture::from_png(solid_png(400, 3000)).unwrap();
        let (editor, cx) =
            cx.add_window_view(|window, cx| ShotEditor::new(picture, false, window, cx));
        let directory = tempfile::tempdir().unwrap();
        editor.update(cx, |editor, _| {
            editor.save_in(directory.path().to_path_buf())
        });
        let sent: Sent = Rc::default();
        let sink = sent.clone();
        cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &ShotEvent, _| {
                if let ShotEvent::Send {
                    path,
                    note,
                    choose_terminal,
                } = event
                {
                    sink.borrow_mut()
                        .push((path.clone(), note.clone(), *choose_terminal));
                }
            })
            .detach();
        });
        draw(cx);
        let color = editor.read_with(cx, |editor, _| editor.mark_rgb());
        let (scale, area_height) = editor.read_with(cx, |editor, _| {
            (
                editor.fit().unwrap().scale,
                f32::from(editor.area.get().unwrap().size.height),
            )
        });
        assert!(
            scale >= 1.,
            "a tall page is shown at its width, not shrunk: {scale}"
        );
        // Scroll to the bottom with the wheel, then draw a box there.
        let middle = window_point(&editor, cx, (200., 10.));
        cx.simulate_event(ScrollEvent {
            position: middle,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-1.0e6))),
            ..Default::default()
        });
        draw(cx);
        let overflow = editor.read_with(cx, |editor, _| editor.fit().unwrap().overflow);
        assert!(overflow > 0. && 3000. * scale > area_height);
        drag(&editor, cx, (100., 2900.), (300., 2960.));
        editor.update_in(cx, |editor, window, cx| editor.send(false, window, cx));
        cx.run_until_parked();
        let sent = sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(pixel(&sent[0].0, 100, 2930), color, "the box's left edge");
        assert_eq!(pixel(&sent[0].0, 200, 2960), color, "the box's bottom edge");
        assert_eq!(
            pixel(&sent[0].0, 200, 100),
            [255, 255, 255],
            "the top is untouched"
        );
    }

    #[gpui::test]
    async fn marks_are_drawn_on_the_picture_and_the_text_box_takes_the_keyboard(
        cx: &mut TestAppContext,
    ) {
        let (editor, _sent, _directory, cx) = open_editor(cx, false);
        drag(&editor, cx, (100., 80.), (300., 220.));
        draw(cx);
        // The marks' layer starts at the picture's corner, not below it.
        let layer = cx.debug_bounds("shot-marks").expect("the marks are drawn");
        let corner = window_point(&editor, cx, (0., 0.));
        assert_eq!(layer.origin, corner);

        editor.update_in(cx, |editor, window, cx| {
            editor.select_tool(Tool::Text, window, cx)
        });
        let at = window_point(&editor, cx, (50., 60.));
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        let focused = editor.update_in(cx, |editor, window, cx| {
            editor
                .text_input
                .as_ref()
                .expect("a text box opened")
                .editor
                .focus_handle(cx)
                .is_focused(window)
        });
        assert!(focused, "typing goes to the text box");
    }

    #[gpui::test]
    async fn a_label_is_part_of_the_saved_picture(cx: &mut TestAppContext) {
        let (editor, sent, _directory, cx) = open_editor(cx, false);
        let color = editor.read_with(cx, |editor, _| editor.mark_rgb());
        editor.update_in(cx, |editor, window, cx| {
            editor.select_tool(Tool::Text, window, cx)
        });
        let at = window_point(&editor, cx, (50., 60.));
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        editor.update_in(cx, |editor, window, cx| {
            let input = editor.text_input.as_ref().expect("a text box opened");
            input
                .editor
                .update(cx, |input, cx| input.set_text("Low contrast", window, cx));
            editor.commit_text(window, cx);
            editor.send(true, window, cx)
        });
        cx.run_until_parked();
        let sent = sent.borrow();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].2, "the agent to send to is chosen");
        // The label's background is the mark's color, drawn even without fonts.
        assert_eq!(pixel(&sent[0].0, 53, 63), color);
        assert_eq!(pixel(&sent[0].0, 350, 250), [255, 255, 255]);
    }

    #[gpui::test]
    async fn framing_an_area_keeps_only_that_part(cx: &mut TestAppContext) {
        let (editor, sent, _directory, cx) = open_editor(cx, true);
        // Until an area is framed there is nothing to send, and a click frames nothing.
        editor.update_in(cx, |editor, window, cx| editor.send(false, window, cx));
        let click = window_point(&editor, cx, (10., 10.));
        cx.simulate_mouse_down(click, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, _| (editor.phase, editor.picture.size)),
            (Phase::Framing, (400, 300))
        );

        drag(&editor, cx, (100., 80.), (300., 220.));
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, _| (editor.phase, editor.picture.size)),
            (Phase::Marking, (200, 140))
        );
        draw(cx);
        editor.update_in(cx, |editor, window, cx| editor.send(false, window, cx));
        cx.run_until_parked();
        let sent = sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            png_size(&std::fs::read(&sent[0].0).unwrap()).unwrap(),
            (200, 140)
        );
    }

    #[gpui::test]
    async fn escape_cancels_the_screenshot_but_first_closes_a_text_box(cx: &mut TestAppContext) {
        let (editor, _sent, directory, cx) = open_editor(cx, false);
        let cancelled = Rc::new(RefCell::new(0));
        let sink = cancelled.clone();
        cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &ShotEvent, _| {
                if matches!(event, ShotEvent::Cancel) {
                    *sink.borrow_mut() += 1;
                }
            })
            .detach();
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.select_tool(Tool::Text, window, cx);
            editor.open_text_input((10., 10.), window, cx);
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.cancel(&menu::Cancel, window, cx)
        });
        assert!(editor.read_with(cx, |editor, _| editor.text_input.is_none()));
        assert_eq!(*cancelled.borrow(), 0);
        editor.update_in(cx, |editor, window, cx| {
            editor.cancel(&menu::Cancel, window, cx)
        });
        assert_eq!(*cancelled.borrow(), 1);
        // Nothing was saved.
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
