//! SOLO: writing to the terminal an AI agent (Claude Code, Codex, ...) runs
//! in: code, positions and diagnostics sent from the editor, and turning on
//! Claude Code's remote control.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use collections::HashMap;
use editor::Editor;
use futures::FutureExt as _;
use gpui::{
    App, AppContext as _, ClipboardItem, Context, DismissEvent, Entity, EntityId, EventEmitter,
    FocusHandle, Focusable, Global, Task, WeakEntity, Window, actions,
};
use language::{DiagnosticSeverity, Point};
use picker::{Picker, PickerDelegate};
use settings::Settings as _;
use solo_actions::agent_terminal::{
    DocumentComment, PageComment, PageIssue, PageSource, SendDiagnosticsToAgent,
    SendDocumentCommentsToAgent, SendLanguageServerErrorToAgent, SendPageCommentsToAgent,
    SendPageReportToAgent, SendPositionToAgent, SendSelectionToAgent,
};
use task::RevealStrategy;
use terminal::terminal_settings::TerminalSettings;
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::{ModalView, Toast, Workspace, item::Item as _, notifications::NotificationId};

use crate::{
    TerminalView, agent_status::AgentStatus, agent_turns::AgentTurns, command_blocks,
    default_working_directory, terminal_panel::TerminalPanel,
};

actions!(
    terminal,
    [
        /// Turns on Claude Code's remote control in this terminal, to carry on
        /// the session from a phone; or, when no Claude Code runs here, starts
        /// one with remote control in a new terminal.
        EnableRemoteControl,
    ]
);

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, _window, cx| {
        if !editor.mode().is_full() {
            return;
        }
        let editor_handle = cx.weak_entity();
        editor
            .register_action({
                let editor = editor_handle.clone();
                move |action: &SendSelectionToAgent, window, cx| {
                    send_from_editor(
                        &editor,
                        action.choose_terminal,
                        selection_context,
                        window,
                        cx,
                    )
                }
            })
            .detach();
        editor
            .register_action({
                let editor = editor_handle.clone();
                move |action: &SendPositionToAgent, window, cx| {
                    send_from_editor(
                        &editor,
                        action.choose_terminal,
                        position_context,
                        window,
                        cx,
                    )
                }
            })
            .detach();
        editor
            .register_action({
                let editor = editor_handle;
                move |action: &SendDiagnosticsToAgent, window, cx| {
                    send_from_editor(
                        &editor,
                        action.choose_terminal,
                        diagnostics_context,
                        window,
                        cx,
                    )
                }
            })
            .detach();
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        // Reached when no terminal has focus; a focused one handles it itself.
        workspace.register_action(|workspace, _: &EnableRemoteControl, window, cx| {
            start_claude_with_remote_control(workspace, window, cx)
        });
        // From a document's preview.
        workspace.register_action(
            |_, action: &SendDocumentCommentsToAgent, window, cx: &mut Context<Workspace>| {
                let workspace = cx.entity();
                let action = action.clone();
                window.defer(cx, move |window, cx| {
                    send_document_comments(&workspace, action, window, cx)
                });
            },
        );
        // From a page in Solo's browser.
        workspace.register_action(
            |_, action: &SendPageCommentsToAgent, window, cx: &mut Context<Workspace>| {
                let workspace = cx.entity();
                let action = action.clone();
                window.defer(cx, move |window, cx| {
                    send_page_comments(&workspace, action, window, cx)
                });
            },
        );
        workspace.register_action(
            |_, action: &SendPageReportToAgent, window, cx: &mut Context<Workspace>| {
                let workspace = cx.entity();
                let action = action.clone();
                window.defer(cx, move |window, cx| {
                    send_page_report(&workspace, action, window, cx)
                });
            },
        );
        // From the language server menu.
        workspace.register_action(
            |_, action: &SendLanguageServerErrorToAgent, window, cx: &mut Context<Workspace>| {
                let workspace = cx.entity();
                let action = action.clone();
                window.defer(cx, move |window, cx| {
                    send_language_server_error(&workspace, action, window, cx)
                });
            },
        );
    })
    .detach();
}

/// When each terminal last had focus, to send to the agent used last.
#[derive(Default)]
struct TerminalFocusHistory(HashMap<EntityId, Instant>);

impl Global for TerminalFocusHistory {}

pub(crate) fn record_terminal_focus(view: EntityId, cx: &mut App) {
    cx.default_global::<TerminalFocusHistory>()
        .0
        .insert(view, Instant::now());
}

fn last_focused(view: EntityId, cx: &App) -> Option<Instant> {
    cx.try_global::<TerminalFocusHistory>()?
        .0
        .get(&view)
        .copied()
}

/// Orders terminals by when they last had focus, most recent first; ones that
/// never had it keep their order, after the others.
pub(crate) fn most_recently_focused_first(views: &mut [Entity<TerminalView>], cx: &App) {
    views.sort_by_key(|view| std::cmp::Reverse(last_focused(view.entity_id(), cx)));
}

/// Whether `message` can go to the prompt of the agent in `view` as one
/// paste: an agent still runs there, and a message of several lines arrives
/// whole (with bracketed paste). Otherwise the shell, or the agent, would take
/// each line as a command or prompt of its own.
pub(crate) fn can_paste_to_agent(view: &TerminalView, message: &str, cx: &App) -> bool {
    view.runs_agent(cx)
        && (!needs_bracketed_paste(message) || view.terminal.read(cx).bracketed_paste_enabled())
}

/// SOLO: whether `message` has more than one line, or control characters
/// (a carriage return, escape sequences, ctrl-c): without bracketed paste
/// they'd reach the agent or the shell as keys, submitting or doing what they
/// stand for (R3 L-S7). A tab or a line break at the end is fine.
pub(crate) fn needs_bracketed_paste(message: &str) -> bool {
    message
        .trim_end()
        .chars()
        .any(|c| c.is_control() && c != '\t')
}

impl TerminalView {
    /// Whether an AI agent is running in this terminal now.
    pub(crate) fn runs_agent(&self, cx: &App) -> bool {
        let extra = &TerminalSettings::get_global(cx).agent_commands;
        let running_agent_command = self
            .terminal
            .read(cx)
            .shell_integration()
            .blocks()
            .last()
            .filter(|block| block.is_running())
            .and_then(|block| block.command.as_deref())
            .is_some_and(|command| command_blocks::is_agent_command(command, extra));
        running_agent_command
            || matches!(
                self.agent_status(),
                Some((
                    _,
                    AgentStatus::Working
                        | AgentStatus::NeedsInput
                        | AgentStatus::Idle
                        | AgentStatus::Finished
                ))
            )
    }
}

/// Terminals running an AI agent, the most recently focused first.
fn agent_terminals(workspace: &Entity<Workspace>, cx: &App) -> Vec<Entity<TerminalView>> {
    let mut views: Vec<_> = command_blocks::terminal_views(workspace, cx)
        .into_iter()
        .filter(|view| view.read(cx).runs_agent(cx))
        .collect();
    most_recently_focused_first(&mut views, cx);
    views
}

/// Shows `view`, opening the terminal panel if it's in there, and focuses it.
pub(crate) fn reveal_terminal_view(
    workspace: &Entity<Workspace>,
    view: &Entity<TerminalView>,
    window: &mut Window,
    cx: &mut App,
) {
    let panel_pane = workspace
        .read(cx)
        .panel::<TerminalPanel>(cx)
        .and_then(|panel| {
            panel
                .read(cx)
                .center
                .panes()
                .into_iter()
                .find(|pane| pane.read(cx).index_for_item(view).is_some())
                .cloned()
        });
    match panel_pane {
        Some(pane) => {
            workspace.update(cx, |workspace, cx| {
                workspace.open_panel::<TerminalPanel>(window, cx)
            });
            pane.update(cx, |pane, cx| {
                if let Some(index) = pane.index_for_item(view) {
                    pane.activate_item(index, true, true, window, cx);
                }
            });
            let focus_handle = view.read(cx).focus_handle.clone();
            window.focus(&focus_handle, cx);
        }
        None => {
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(view, true, true, window, cx);
            });
        }
    }
}

fn show_toast<T: 'static>(workspace: &Entity<Workspace>, message: impl Into<String>, cx: &mut App) {
    let message = message.into();
    workspace.update(cx, |workspace, cx| {
        workspace.show_toast(
            Toast::new(NotificationId::unique::<T>(), message).autohide(),
            cx,
        );
    });
}

// Sending from the editor.

/// What to send to an agent, with absolute paths: they're shown relative to
/// the directory the agent runs in, known once the terminal is picked.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AgentContext {
    Selections(Vec<SelectedCode>),
    Position {
        path: PathBuf,
        line: u32,
    },
    Diagnostics {
        path: PathBuf,
        diagnostics: Vec<DiagnosticLine>,
    },
    DocumentComments {
        path: PathBuf,
        comments: Vec<DocumentComment>,
    },
    PageComments {
        url: String,
        comments: Vec<PageComment>,
        issues: Vec<PageIssue>,
    },
    PageReport {
        url: String,
        screenshot: Option<PathBuf>,
        note: String,
        issues: Vec<PageIssue>,
    },
    LanguageServerError {
        server_name: String,
        message: String,
        program: Option<String>,
        version: Option<String>,
        log_lines: Vec<String>,
    },
}

/// How many characters of one error's text, or of a request's path, go to an agent.
const MAX_ISSUE_CHARS: usize = 500;

/// `text` on one line, without control characters (a page could put an
/// escape sequence in an error message), cut to `MAX_ISSUE_CHARS`.
fn one_line(text: &str) -> String {
    let mut line = String::new();
    for character in text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|character| !character.is_control())
    {
        if line.chars().count() == MAX_ISSUE_CHARS {
            line.push('…');
            break;
        }
        line.push(character);
    }
    line
}

/// The page's errors as a list, one per line, with a heading like
/// "Page errors (2):" in English or Chinese.
fn page_issues_lines(issues: &[PageIssue], chinese: bool) -> String {
    let mut lines = if chinese {
        format!("页面报错（{}）：\n", issues.len())
    } else {
        format!("Page errors ({}):\n", issues.len())
    };
    for issue in issues {
        match issue {
            PageIssue::Console { message, location } => {
                let message = one_line(message);
                match location {
                    Some(location) => {
                        lines.push_str(&format!("- {message}  {}\n", one_line(location)))
                    }
                    None => lines.push_str(&format!("- {message}\n")),
                }
            }
            PageIssue::Request {
                method,
                path,
                status,
            } => lines.push_str(&format!(
                "- {} {}  {}\n",
                one_line(method),
                one_line(path),
                one_line(status)
            )),
        }
    }
    lines
}

/// The text of a page screenshot sent to an agent: its path, the page, the
/// note and the page's errors.
fn page_report_message(
    url: &str,
    screenshot: Option<&Path>,
    note: &str,
    issues: &[PageIssue],
    chinese: bool,
) -> String {
    let label = |english: &'static str, chinese_text: &'static str| {
        if chinese { chinese_text } else { english }
    };
    let mut message = String::new();
    if let Some(screenshot) = screenshot {
        let screenshot = screenshot.to_string_lossy().replace('\\', "/");
        message.push_str(&format!(
            "{}{screenshot}\n",
            label("Screenshot: ", "请看这张截图：")
        ));
    }
    message.push_str(&format!("{}{url}\n", label("Page: ", "页面：")));
    let note = note.trim();
    if !note.is_empty() {
        // Continuation lines are indented to keep the note one item.
        let note = note.replace('\n', "\n  ");
        message.push_str(&format!("{}{note}\n", label("Note: ", "我的说明：")));
    }
    if !issues.is_empty() {
        message.push_str(&page_issues_lines(issues, chinese));
    }
    message
}

/// How many lines of a language server's log go to an agent, the last ones.
const MAX_LANGUAGE_SERVER_LOG_LINES: usize = 30;
/// How many characters of a language server's error go to an agent.
const MAX_LANGUAGE_SERVER_ERROR_CHARS: usize = 2000;

/// `text` without terminal escape sequences or other control characters but
/// line breaks: a server's output can color its text. A lone carriage return
/// counts as a line break (a terminal would go back over the line). Tabs
/// become four spaces. Leading whitespace is kept when `keep_indent` (a log
/// line's indent, as in a stack trace).
fn clean_server_text(text: &str, keep_indent: bool) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let plain = terminal::strip_ansi_text(text.as_bytes());
    let plain = if keep_indent {
        plain.trim_end()
    } else {
        plain.trim()
    };
    let mut clean = String::new();
    for character in plain.chars() {
        match character {
            '\n' => clean.push('\n'),
            '\t' => clean.push_str("    "),
            character if character.is_control() => {}
            character => clean.push(character),
        }
    }
    clean
}

/// `text` cut to `max_chars`, with "…" when it was longer.
fn cut_to(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// The text of a language server's error sent to an agent: what failed, its
/// program and version, the error and the end of its log. Lines with nothing
/// to say are left out.
fn language_server_error_message(
    server_name: &str,
    message: &str,
    program: Option<&str>,
    version: Option<&str>,
    log_lines: &[String],
    chinese: bool,
) -> String {
    let server_name = one_line(server_name);
    let mut text = if chinese {
        format!("Solo 的语言服务器 {server_name} 出错了，请帮我找出原因并修好。\n")
    } else {
        format!("Solo's language server {server_name} failed. Please find the cause and fix it.\n")
    };
    let label = |english: &'static str, chinese_text: &'static str| {
        if chinese { chinese_text } else { english }
    };
    if let Some(program) = program.map(one_line).filter(|program| !program.is_empty()) {
        text.push_str(&format!("{}{program}\n", label("Program: ", "程序：")));
    }
    if let Some(version) = version.map(one_line).filter(|version| !version.is_empty()) {
        text.push_str(&format!("{}{version}\n", label("Version: ", "版本：")));
    }
    let mut cleaned = cut_to(
        &clean_server_text(message, false),
        MAX_LANGUAGE_SERVER_ERROR_CHARS,
    );
    if cleaned.is_empty() {
        // Nothing but control characters is left: say what there was.
        cleaned = one_line(message);
    }
    if !cleaned.is_empty() {
        // Continuation lines are indented to keep the error one item; an
        // empty line stays empty.
        let message = cleaned
            .replace('\n', "\n  ")
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n");
        text.push_str(&format!("{}{message}\n", label("Error: ", "错误：")));
    }
    let log_lines = log_lines
        .iter()
        .flat_map(|line| {
            clean_server_text(line, true)
                .lines()
                .map(|line| line.trim_end().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let log_lines = &log_lines[log_lines
        .len()
        .saturating_sub(MAX_LANGUAGE_SERVER_LOG_LINES)..];
    if !log_lines.is_empty() {
        let log = log_lines
            .iter()
            .map(|line| cut_to(line, MAX_ISSUE_CHARS))
            .collect::<Vec<_>>()
            .join("\n");
        let fence = code_fence(&log);
        let heading = match (chinese, log_lines.len()) {
            (true, count) => format!("日志（最后 {count} 行）："),
            (false, 1) => "Log (last line):".to_string(),
            (false, count) => format!("Log (last {count} lines):"),
        };
        text.push_str(&format!("{heading}\n{fence}text\n{log}\n{fence}\n"));
    }
    text
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SelectedCode {
    pub path: PathBuf,
    /// 1-based, inclusive.
    pub start_line: u32,
    pub end_line: u32,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiagnosticLine {
    /// 1-based.
    pub line: u32,
    pub column: u32,
    pub is_error: bool,
    pub message: String,
    pub source: Option<String>,
}

/// `path` as the agent should see it: relative to the directory it runs in
/// when inside it (with `/`, which every agent and shell takes), else as is.
pub(crate) fn display_path(path: &Path, agent_directory: Option<&Path>) -> String {
    if let Some(relative) = agent_directory
        .and_then(|directory| path.strip_prefix(directory).ok())
        .filter(|relative| !relative.as_os_str().is_empty())
    {
        return relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
    }
    path.to_string_lossy().into_owned()
}

/// A Markdown code fence that the code can't end early.
fn code_fence(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for character in text.chars() {
        if character == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

fn line_range(start_line: u32, end_line: u32) -> String {
    if start_line == end_line {
        start_line.to_string()
    } else {
        format!("{start_line}-{end_line}")
    }
}

impl AgentContext {
    /// The text to paste into the agent's prompt. Multi-line text ends with a
    /// newline, so what the user types next starts on a line of its own.
    pub(crate) fn message(&self, agent_directory: Option<&Path>) -> String {
        match self {
            AgentContext::Selections(selections) => {
                let mut message = String::new();
                for selection in selections {
                    let path = display_path(&selection.path, agent_directory);
                    let fence = code_fence(&selection.text);
                    let language = selection
                        .path
                        .extension()
                        .map(|extension| extension.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    let code = selection.text.strip_suffix('\n').unwrap_or(&selection.text);
                    let code = code.strip_suffix('\r').unwrap_or(code);
                    message.push_str(&format!(
                        "{path}:{}\n{fence}{language}\n{code}\n{fence}\n",
                        line_range(selection.start_line, selection.end_line)
                    ));
                }
                message
            }
            AgentContext::Position { path, line } => {
                format!("@{}:{line} ", display_path(path, agent_directory))
            }
            AgentContext::Diagnostics { path, diagnostics } => {
                let path = display_path(path, agent_directory);
                let mut message = format!("Errors and warnings in {path}:\n");
                for diagnostic in diagnostics {
                    let severity = if diagnostic.is_error {
                        "error"
                    } else {
                        "warning"
                    };
                    let source = diagnostic
                        .source
                        .as_ref()
                        .map(|source| format!(" [{source}]"))
                        .unwrap_or_default();
                    // Continuation lines are indented to keep each diagnostic one item.
                    let text = diagnostic.message.trim_end().replace('\n', "\n  ");
                    message.push_str(&format!(
                        "- {path}:{}:{} {severity}{source}: {text}\n",
                        diagnostic.line, diagnostic.column
                    ));
                }
                message
            }
            AgentContext::DocumentComments { path, comments } => {
                let path = display_path(path, agent_directory);
                let mut message = format!("Comments on {path}:\n");
                for comment in comments {
                    // Continuation lines are indented to keep each comment one item.
                    let text = comment.comment.trim().replace('\n', "\n  ");
                    let quote = comment.quote.replace('"', "'");
                    message.push_str(&format!(
                        "- {path}:{} — \"{quote}\" — {text}\n",
                        line_range(comment.start_line, comment.end_line)
                    ));
                }
                message
            }
            AgentContext::PageReport {
                url,
                screenshot,
                note,
                issues,
            } => page_report_message(
                url,
                screenshot.as_deref(),
                note,
                issues,
                util::i18n::is_chinese(),
            ),
            AgentContext::PageComments {
                url,
                comments,
                issues,
            } => page_comments_message(url, comments, issues, util::i18n::is_chinese()),
            AgentContext::LanguageServerError {
                server_name,
                message,
                program,
                version,
                log_lines,
            } => language_server_error_message(
                server_name,
                message,
                program.as_deref(),
                version.as_deref(),
                log_lines,
                util::i18n::is_chinese(),
            ),
        }
    }
}

/// The text for comments on a page. `chinese` is the language of the labels
/// Solo adds, so a test can ask for either.
/// The page's errors, if any, follow the comments.
fn page_comments_message(
    url: &str,
    comments: &[PageComment],
    issues: &[PageIssue],
    chinese: bool,
) -> String {
    let mut message = format!("Comments on {url}:\n");
    for comment in comments {
        // Continuation lines are indented to keep each comment one item.
        let text = comment.comment.trim().replace('\n', "\n  ");
        let quote = comment.text.replace('"', "'");
        if quote.is_empty() {
            message.push_str(&format!("- {} — {text}\n", comment.selector));
        } else {
            message.push_str(&format!("- {} \"{quote}\" — {text}\n", comment.selector));
        }
        if let Some(source) = &comment.source {
            let line = page_source_line(source, chinese);
            message.push_str(&format!("  {line}\n"));
        }
        if !comment.html.is_empty() {
            // On one line, so the HTML can't look like more items.
            let html = comment
                .html
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            message.push_str(&format!("  html: {html}\n"));
        }
        if !comment.styles.is_empty() {
            let styles = comment
                .styles
                .iter()
                .map(|(name, value)| format!("{name} {value}"))
                .collect::<Vec<_>>()
                .join("; ");
            message.push_str(&format!("  style: {styles}\n"));
        }
        if let Some(screenshot) = &comment.screenshot {
            let screenshot = screenshot.to_string_lossy().replace('\\', "/");
            message.push_str(&format!("  screenshot: {screenshot}\n"));
        }
    }
    if !issues.is_empty() {
        message.push_str(&page_issues_lines(issues, chinese));
    }
    message
}

/// Where a commented element is in the page's source: the file and line, and
/// the component it's in.
fn page_source_line(source: &PageSource, chinese: bool) -> String {
    let location = source.location();
    // On one line, whatever the page put in the names.
    let one_line = |text: &str| -> String {
        text.chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect()
    };
    let location = one_line(&location);
    let component = source.component.as_deref().map(one_line);
    match (chinese, component) {
        (true, Some(name)) => format!("源码：{location}（组件 {name}）"),
        (true, None) => format!("源码：{location}"),
        (false, Some(name)) => format!("source: {location} (component {name})"),
        (false, None) => format!("source: {location}"),
    }
}

fn buffer_path(buffer: &language::BufferSnapshot, cx: &App) -> Option<PathBuf> {
    let file = buffer.file()?;
    Some(match file.as_local() {
        Some(local) => local.abs_path(cx),
        None => file.full_path(cx),
    })
}

/// Why nothing can be sent, for the toast.
type ContextResult = Result<AgentContext, &'static str>;

fn selection_context(editor: &mut Editor, cx: &mut Context<Editor>) -> ContextResult {
    let display_snapshot = editor.display_snapshot(cx);
    let selections = editor.selections.all::<Point>(&display_snapshot);
    if selections.iter().all(|selection| selection.is_empty()) {
        return position_context(editor, cx);
    }
    let multibuffer = editor.buffer().read(cx).snapshot(cx);
    let selected = selections
        .iter()
        .filter(|selection| !selection.is_empty())
        .filter_map(|selection| {
            let (buffer, range) = multibuffer.range_to_buffer_range(selection.range())?;
            let path = buffer_path(buffer, cx)?;
            let start_line = range.start.row + 1;
            let mut end_line = range.end.row + 1;
            // A selection of whole lines ends at the start of the next one.
            if range.end.column == 0 && end_line > start_line {
                end_line -= 1;
            }
            Some(SelectedCode {
                path,
                start_line,
                end_line,
                text: buffer.text_for_range(range).collect(),
            })
        })
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Err(util::i18n::tr(
            "The selection isn't in a saved file",
            "选区不在已保存的文件里",
        ));
    }
    Ok(AgentContext::Selections(selected))
}

fn position_context(editor: &mut Editor, cx: &mut Context<Editor>) -> ContextResult {
    let display_snapshot = editor.display_snapshot(cx);
    let head = editor.selections.newest::<Point>(&display_snapshot).head();
    let multibuffer = editor.buffer().read(cx).snapshot(cx);
    multibuffer
        .point_to_buffer_point(head)
        .and_then(|(buffer, point)| {
            Some(AgentContext::Position {
                path: buffer_path(buffer, cx)?,
                line: point.row + 1,
            })
        })
        .ok_or(util::i18n::tr(
            "The cursor isn't in a saved file",
            "光标不在已保存的文件里",
        ))
}

fn diagnostics_context(editor: &mut Editor, cx: &mut Context<Editor>) -> ContextResult {
    let not_in_file = util::i18n::tr("The cursor isn't in a saved file", "光标不在已保存的文件里");
    let buffer = editor.active_buffer(cx).ok_or(not_in_file)?;
    let snapshot = buffer.read(cx).snapshot();
    let path = buffer_path(&snapshot, cx).ok_or(not_in_file)?;
    let mut diagnostics = snapshot
        .diagnostics_in_range::<_, Point>(0..snapshot.len(), false)
        .filter(|entry| entry.diagnostic.is_primary)
        .filter(|entry| {
            entry.diagnostic.severity == DiagnosticSeverity::ERROR
                || entry.diagnostic.severity == DiagnosticSeverity::WARNING
        })
        .map(|entry| DiagnosticLine {
            line: entry.range.start.row + 1,
            column: entry.range.start.column + 1,
            is_error: entry.diagnostic.severity == DiagnosticSeverity::ERROR,
            message: entry.diagnostic.message.to_string(),
            source: entry.diagnostic.source.clone(),
        })
        .collect::<Vec<_>>();
    if diagnostics.is_empty() {
        return Err(util::i18n::tr(
            "No errors or warnings in this file",
            "这个文件没有错误或警告",
        ));
    }
    diagnostics.sort_by_key(|diagnostic| (diagnostic.line, diagnostic.column));
    Ok(AgentContext::Diagnostics { path, diagnostics })
}

fn send_from_editor(
    editor: &WeakEntity<Editor>,
    choose_terminal: bool,
    gather: fn(&mut Editor, &mut Context<Editor>) -> ContextResult,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((workspace, context)) = editor
        .update(cx, |editor, cx| {
            Some((editor.workspace()?, gather(editor, cx)))
        })
        .ok()
        .flatten()
    else {
        return;
    };
    let context = match context {
        Ok(context) => context,
        Err(reason) => {
            struct NothingToSendToast;
            show_toast::<NothingToSendToast>(&workspace, reason, cx);
            return;
        }
    };
    let agents = agent_terminals(&workspace, cx);
    let Some(last_used) = agents.first() else {
        cx.write_to_clipboard(ClipboardItem::new_string(context.message(None)));
        struct NoAgentToast;
        show_toast::<NoAgentToast>(
            &workspace,
            util::i18n::tr(
                "No terminal is running an AI agent; copied to the clipboard instead",
                "没有终端在运行 AI agent，已改为复制到剪贴板",
            ),
            cx,
        );
        return;
    };
    if !choose_terminal || agents.len() == 1 {
        let last_used = last_used.clone();
        send_to_agent_terminal(&workspace, &last_used, &context, window, cx);
        return;
    }
    let weak_workspace = workspace.downgrade();
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            AgentTerminalPicker::new(weak_workspace, agents, context, window, cx)
        })
    });
}

/// Sends comments written on a document to the agent that last changed it,
/// or else to the one used last.
fn send_document_comments(
    workspace: &Entity<Workspace>,
    action: SendDocumentCommentsToAgent,
    window: &mut Window,
    cx: &mut App,
) {
    if action.comments.is_empty() {
        return;
    }
    let author =
        AgentTurns::try_global(cx).and_then(|turns| turns.read(cx).last_to_change(&action.path));
    let mut agents = agent_terminals(workspace, cx);
    if let Some(author) = author
        && let Some(ix) = agents.iter().position(|agent| agent.entity_id() == author)
    {
        let author = agents.remove(ix);
        agents.insert(0, author);
    }
    let context = AgentContext::DocumentComments {
        path: action.path,
        comments: action.comments,
    };
    let Some(agent) = agents.first() else {
        cx.write_to_clipboard(ClipboardItem::new_string(context.message(None)));
        struct NoAgentForCommentsToast;
        show_toast::<NoAgentForCommentsToast>(
            workspace,
            util::i18n::tr(
                "No terminal is running an AI agent; copied the comments to the clipboard instead",
                "没有终端在运行 AI agent，批注已改为复制到剪贴板",
            ),
            cx,
        );
        return;
    };
    let agent = agent.clone();
    send_to_agent_terminal(workspace, &agent, &context, window, cx);
}

/// Sends comments on a web page to the agent used last, or to one to choose.
/// Without an agent terminal they're copied to the clipboard.
fn send_page_comments(
    workspace: &Entity<Workspace>,
    action: SendPageCommentsToAgent,
    window: &mut Window,
    cx: &mut App,
) {
    if action.comments.is_empty() {
        return;
    }
    let context = AgentContext::PageComments {
        url: action.url,
        comments: action.comments,
        issues: action.issues,
    };
    send_page_context(workspace, context, action.choose_terminal, window, cx);
}

/// Sends a page screenshot with a note, or the page's errors alone, to the
/// agent used last or to one to choose. Without an agent terminal the text is
/// copied to the clipboard.
fn send_page_report(
    workspace: &Entity<Workspace>,
    action: SendPageReportToAgent,
    window: &mut Window,
    cx: &mut App,
) {
    if action.screenshot.is_none() && action.issues.is_empty() {
        return;
    }
    let context = AgentContext::PageReport {
        url: action.url,
        screenshot: action.screenshot,
        note: action.note,
        issues: action.issues,
    };
    send_page_context(workspace, context, action.choose_terminal, window, cx);
}

/// Sends a language server's error to the agent used last; without an agent
/// terminal the text is copied to the clipboard.
fn send_language_server_error(
    workspace: &Entity<Workspace>,
    action: SendLanguageServerErrorToAgent,
    window: &mut Window,
    cx: &mut App,
) {
    let context = AgentContext::LanguageServerError {
        server_name: action.server_name,
        message: action.message,
        program: action.program,
        version: action.version,
        log_lines: action.log_lines,
    };
    send_page_context(workspace, context, false, window, cx);
}

fn send_page_context(
    workspace: &Entity<Workspace>,
    context: AgentContext,
    choose_terminal: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let agents = agent_terminals(workspace, cx);
    let Some(last_used) = agents.first() else {
        cx.write_to_clipboard(ClipboardItem::new_string(context.message(None)));
        struct NoAgentForPageCommentsToast;
        show_toast::<NoAgentForPageCommentsToast>(
            workspace,
            util::i18n::tr(
                "No terminal is running an AI agent; copied the text to the clipboard instead",
                "没有终端在运行 AI agent，内容已改为复制到剪贴板",
            ),
            cx,
        );
        return;
    };
    if !choose_terminal || agents.len() == 1 {
        let last_used = last_used.clone();
        send_to_agent_terminal(workspace, &last_used, &context, window, cx);
        return;
    }
    let weak_workspace = workspace.downgrade();
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            AgentTerminalPicker::new(weak_workspace, agents, context, window, cx)
        })
    });
}

/// Pastes `context` into the agent's prompt and switches to its terminal.
fn send_to_agent_terminal(
    workspace: &Entity<Workspace>,
    agent: &Entity<TerminalView>,
    context: &AgentContext,
    window: &mut Window,
    cx: &mut App,
) {
    let terminal = agent.read(cx).terminal.clone();
    let directory = terminal.read(cx).working_directory();
    let message = context.message(directory.as_deref());
    // Without bracketed paste each line would reach the agent as a prompt of its own.
    if needs_bracketed_paste(&message) && !terminal.read(cx).bracketed_paste_enabled() {
        cx.write_to_clipboard(ClipboardItem::new_string(message));
        struct NoBracketedPasteToast;
        show_toast::<NoBracketedPasteToast>(
            workspace,
            util::i18n::tr(
                "The agent isn't accepting pasted text right now; copied to the clipboard instead",
                "agent 现在不接受粘贴，已改为复制到剪贴板",
            ),
            cx,
        );
        return;
    }
    terminal.update(cx, |terminal, _| terminal.paste(&message));
    reveal_terminal_view(workspace, agent, window, cx);
}

struct AgentTerminalPicker {
    picker: Entity<Picker<AgentTerminalPickerDelegate>>,
}

impl AgentTerminalPicker {
    fn new(
        workspace: WeakEntity<Workspace>,
        agents: Vec<Entity<TerminalView>>,
        context: AgentContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let labels = agents
            .iter()
            .map(|agent| {
                let view = agent.read(cx);
                let title = view.tab_content_text(0, cx);
                match view.agent_status() {
                    Some((name, status)) => format!("{name} · {} — {title}", status.label()).into(),
                    None => title,
                }
            })
            .collect();
        let delegate = AgentTerminalPickerDelegate {
            picker: cx.entity().downgrade(),
            workspace,
            agents,
            labels,
            context,
            selected_index: 0,
        };
        let picker = cx.new(|cx| Picker::nonsearchable_uniform_list(delegate, window, cx));
        Self { picker }
    }
}

impl Render for AgentTerminalPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

impl Focusable for AgentTerminalPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for AgentTerminalPicker {}
impl ModalView for AgentTerminalPicker {}

struct AgentTerminalPickerDelegate {
    picker: WeakEntity<AgentTerminalPicker>,
    workspace: WeakEntity<Workspace>,
    agents: Vec<Entity<TerminalView>>,
    labels: Vec<SharedString>,
    context: AgentContext,
    selected_index: usize,
}

impl PickerDelegate for AgentTerminalPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "agent terminal picker"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        util::i18n::tr("Send to which agent?", "发送给哪个 agent？").into()
    }

    fn match_count(&self) -> usize {
        self.agents.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        _query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let agent = self.agents.get(self.selected_index).cloned();
        let workspace = self.workspace.upgrade();
        let context = self.context.clone();
        self.dismissed(window, cx);
        if let Some((agent, workspace)) = agent.zip(workspace) {
            window.defer(cx, move |window, cx| {
                send_to_agent_terminal(&workspace, &agent, &context, window, cx)
            });
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::Terminal).color(Color::Muted))
                .child(Label::new(self.labels.get(ix)?.clone()).truncate()),
        )
    }
}

// Remote control.

/// What turning on remote control does for a terminal, by the agent in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteControl {
    /// Claude Code waits for a prompt: type `/remote-control` into it.
    Type,
    /// Claude Code is busy; typing now would queue up behind its turn.
    WaitUntilIdle,
    /// No Claude Code runs here: start one with remote control elsewhere.
    StartNew,
}

pub(crate) fn remote_control_for(agent: Option<(&str, AgentStatus)>) -> RemoteControl {
    match agent {
        Some((name, status)) if name.eq_ignore_ascii_case("claude") => match status {
            // A prompt waiting for an answer would take the typed Enter as one.
            AgentStatus::Working | AgentStatus::NeedsInput => RemoteControl::WaitUntilIdle,
            AgentStatus::Idle | AgentStatus::Finished => RemoteControl::Type,
            AgentStatus::Done | AgentStatus::Failed => RemoteControl::StartNew,
        },
        _ => RemoteControl::StartNew,
    }
}

const REMOTE_CONTROL_COMMAND: &str = "/remote-control";
/// Enter goes in a write of its own, so the agent reads it as a key press
/// rather than as part of the text typed before it.
const ENTER_DELAY: Duration = Duration::from_millis(100);

pub(crate) fn remote_control_label() -> &'static str {
    util::i18n::tr("Enable Remote Control", "开启手机控制")
}

impl TerminalView {
    /// Whether the menus offer to turn on remote control: Claude Code runs here.
    pub(crate) fn offers_remote_control(&self) -> bool {
        !self.read_only && remote_control_for(self.agent_status()) != RemoteControl::StartNew
    }

    pub(crate) fn enable_remote_control(
        &mut self,
        _: &EnableRemoteControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let remote_control = if self.read_only {
            RemoteControl::StartNew
        } else {
            remote_control_for(self.agent_status())
        };
        match remote_control {
            RemoteControl::Type => {
                self.terminal.update(cx, |terminal, _| {
                    terminal.input(REMOTE_CONTROL_COMMAND.as_bytes().to_vec())
                });
                let terminal = self.terminal.downgrade();
                cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(ENTER_DELAY).await;
                    terminal
                        .update(cx, |terminal, _| terminal.input(b"\r".to_vec()))
                        .ok();
                })
                .detach();
            }
            RemoteControl::WaitUntilIdle => {
                struct ClaudeBusyToast;
                show_toast::<ClaudeBusyToast>(
                    &workspace,
                    util::i18n::tr(
                        "Claude is working. Enable remote control once it's idle.",
                        "Claude 正在工作，等它空闲后再开启手机控制",
                    ),
                    cx,
                );
            }
            RemoteControl::StartNew => workspace.update(cx, |workspace, cx| {
                start_claude_with_remote_control(workspace, window, cx)
            }),
        }
    }
}

const SHELL_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens a terminal and runs `claude --remote-control` in it once its shell is up.
fn start_claude_with_remote_control(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    start_in_new_terminal(workspace, "claude --remote-control", window, cx);
}

/// Opens a terminal in the panel and runs `command` in it once its shell is up.
pub(crate) fn start_in_new_terminal(
    workspace: &mut Workspace,
    command: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<TerminalPanel>(cx) else {
        return;
    };
    let working_directory = default_working_directory(workspace, cx);
    let new_terminal = panel.update(cx, |panel, cx| {
        panel.add_terminal_shell(false, working_directory, RevealStrategy::Always, window, cx)
    });
    let input = format!("{command}\r").into_bytes();
    let command = command.to_owned();
    cx.spawn(async move |_, cx| {
        let terminal = new_terminal.await?;
        let is_pty = terminal.read_with(cx, |terminal, _| terminal.is_pty())?;
        if !is_pty {
            terminal.update(cx, |terminal, _| terminal.write_init_command(input))?;
            return anyhow::Ok(());
        }
        let startup = terminal.update(cx, |terminal, _| {
            terminal.start_init_command_startup_handshake()
        })?;
        let timeout = cx.background_executor().timer(SHELL_STARTUP_TIMEOUT);
        futures::select_biased! {
            _ = startup.fuse() => {}
            _ = timeout.fuse() => {}
        }
        terminal.update(cx, |terminal, cx| {
            if !terminal.write_init_command_after_startup(input, cx) {
                log::debug!("not running {command:?}: the terminal got input first");
            }
        })?;
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    #[test]
    fn test_display_path() {
        let root = std::env::temp_dir().join("project");
        let file = root.join("src").join("main.rs");
        assert_eq!(display_path(&file, Some(&root)), "src/main.rs");
        assert_eq!(
            display_path(&file, Some(&std::env::temp_dir().join("other"))),
            file.to_string_lossy()
        );
        assert_eq!(display_path(&file, None), file.to_string_lossy());
    }

    #[test]
    fn test_selection_message() {
        let text = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        let context = AgentContext::Selections(vec![SelectedCode {
            path: path("src/lib.rs"),
            start_line: 11,
            end_line: 20,
            text: text.clone(),
        }]);
        let message = context.message(None);
        assert_eq!(
            message,
            format!("src/lib.rs:11-20\n```rs\n{}\n```\n", text.trim_end())
        );

        let one_line = AgentContext::Selections(vec![SelectedCode {
            path: path("Makefile"),
            start_line: 3,
            end_line: 3,
            text: "all: build".into(),
        }]);
        assert_eq!(one_line.message(None), "Makefile:3\n```\nall: build\n```\n");
    }

    #[test]
    fn test_selection_containing_a_fence() {
        let context = AgentContext::Selections(vec![SelectedCode {
            path: path("README.md"),
            start_line: 1,
            end_line: 3,
            text: "```sh\nls\n```".into(),
        }]);
        assert_eq!(
            context.message(None),
            "README.md:1-3\n````md\n```sh\nls\n```\n````\n"
        );
    }

    #[test]
    fn test_position_message() {
        let context = AgentContext::Position {
            path: path("src/main.rs"),
            line: 42,
        };
        assert_eq!(context.message(None), "@src/main.rs:42 ");
    }

    #[test]
    fn test_diagnostics_message() {
        let context = AgentContext::Diagnostics {
            path: path("src/main.rs"),
            diagnostics: vec![
                DiagnosticLine {
                    line: 3,
                    column: 5,
                    is_error: true,
                    message: "mismatched types\nexpected `u32`".into(),
                    source: Some("rustc".into()),
                },
                DiagnosticLine {
                    line: 9,
                    column: 1,
                    is_error: false,
                    message: "unused variable".into(),
                    source: None,
                },
            ],
        };
        assert_eq!(
            context.message(None),
            "Errors and warnings in src/main.rs:\n\
             - src/main.rs:3:5 error [rustc]: mismatched types\n  expected `u32`\n\
             - src/main.rs:9:1 warning: unused variable\n"
        );
    }

    #[test]
    fn test_document_comments_message() {
        let context = AgentContext::DocumentComments {
            path: path("docs/plan.md"),
            comments: vec![
                DocumentComment {
                    start_line: 4,
                    end_line: 4,
                    quote: "Use a \"cache\" here".into(),
                    comment: "Why not keep it simple?".into(),
                },
                DocumentComment {
                    start_line: 10,
                    end_line: 12,
                    quote: "Step three".into(),
                    comment: "Split this step.\nAnd test it.".into(),
                },
            ],
        };
        assert_eq!(
            context.message(None),
            concat!(
                "Comments on docs/plan.md:\n",
                "- docs/plan.md:4 — \"Use a 'cache' here\" — Why not keep it simple?\n",
                "- docs/plan.md:10-12 — \"Step three\" — Split this step.\n  And test it.\n",
            )
        );
    }

    #[test]
    fn test_needs_bracketed_paste() {
        assert!(!needs_bracketed_paste("fix the build"));
        assert!(!needs_bracketed_paste("a\tb\n"));
        assert!(!needs_bracketed_paste("done\r\n"));
        assert!(needs_bracketed_paste("one\ntwo"));
        assert!(needs_bracketed_paste("one\rrm -rf x"));
        assert!(needs_bracketed_paste("text\x1b[Z"));
        assert!(needs_bracketed_paste("stop\x03 now"));
        assert!(needs_bracketed_paste("next\u{85}line"));
    }

    #[test]
    fn test_page_comments_message() {
        let context = AgentContext::PageComments {
            issues: Vec::new(),
            url: "http://localhost:5173/settings".into(),
            comments: vec![
                PageComment {
                    selector: "h2.title".into(),
                    text: "账户设置".into(),
                    html: "<h2 class=\"title\">账户设置</h2>".into(),
                    styles: vec![
                        ("font-size".into(), "16px".into()),
                        ("font-weight".into(), "600".into()),
                        ("color".into(), "#1f2430".into()),
                    ],
                    screenshot: Some(PathBuf::from(
                        r"C:\Users\me\AppData\Local\Solo\browser\picks\1.png",
                    )),
                    source: None,
                    comment: "字号改成 20px".into(),
                },
                PageComment {
                    selector: "button.save".into(),
                    text: "Say \"hi\"".into(),
                    html: "<button class=\"save\">\n  Say \"hi\"\n</button>".into(),
                    styles: Vec::new(),
                    screenshot: None,
                    source: None,
                    comment: "Make it the primary color.\nAnd 8px from Cancel.".into(),
                },
                PageComment {
                    selector: "div:nth-child(2)".into(),
                    comment: "Remove this".into(),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            context.message(None),
            concat!(
                "Comments on http://localhost:5173/settings:\n",
                "- h2.title \"账户设置\" — 字号改成 20px\n",
                "  html: <h2 class=\"title\">账户设置</h2>\n",
                "  style: font-size 16px; font-weight 600; color #1f2430\n",
                "  screenshot: C:/Users/me/AppData/Local/Solo/browser/picks/1.png\n",
                "- button.save \"Say 'hi'\" — Make it the primary color.\n  And 8px from Cancel.\n",
                "  html: <button class=\"save\"> Say \"hi\" </button>\n",
                "- div:nth-child(2) — Remove this\n",
            )
        );
    }

    #[test]
    fn test_page_source_line() {
        let source = PageSource {
            file: "src/components/TodoItem.tsx".into(),
            abs_path: None,
            line: Some(24),
            column: Some(7),
            component: Some("TodoItem".into()),
        };
        assert_eq!(
            page_source_line(&source, false),
            "source: src/components/TodoItem.tsx:24 (component TodoItem)"
        );
        assert_eq!(
            page_source_line(&source, true),
            "源码：src/components/TodoItem.tsx:24（组件 TodoItem）"
        );
        let file_only = PageSource {
            file: "src/App.vue".into(),
            line: None,
            component: None,
            ..source
        };
        assert_eq!(page_source_line(&file_only, false), "source: src/App.vue");
        assert_eq!(page_source_line(&file_only, true), "源码：src/App.vue");
    }

    /// The message in each language, whatever the language of the computer
    /// the test runs on; a page can't add lines of its own through the source.
    #[test]
    fn test_page_comments_message_with_a_source_in_both_languages() {
        let comments = vec![PageComment {
            selector: "li".into(),
            comment: "gray out".into(),
            source: Some(PageSource {
                file: "src/a.tsx\n- injected".into(),
                line: Some(2),
                component: Some("A\r\nB".into()),
                ..Default::default()
            }),
            ..Default::default()
        }];
        assert_eq!(
            page_comments_message("http://h/", &comments, &[], true),
            "Comments on http://h/:\n- li — gray out\n  源码：src/a.tsx - injected:2（组件 A  B）\n"
        );
        assert_eq!(
            page_comments_message("http://h/", &comments, &[], false),
            "Comments on http://h/:\n- li — gray out\n  source: src/a.tsx - injected:2 (component A  B)\n"
        );
    }

    #[gpui::test]
    async fn test_page_comments_with_a_source_without_an_agent_go_to_the_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let action = SendPageCommentsToAgent {
            url: "http://localhost:5173/".into(),
            comments: vec![PageComment {
                selector: "li.todo".into(),
                comment: "gray out when done".into(),
                source: Some(PageSource {
                    file: "src/components/TodoItem.tsx".into(),
                    line: Some(24),
                    component: Some("TodoItem".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            choose_terminal: false,
            issues: Vec::new(),
        };
        window
            .update(cx, |_, window, cx| {
                send_page_comments(&workspace, action, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let pasted = cx
            .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .unwrap_or_default();
        let expected = page_source_line(
            &PageSource {
                file: "src/components/TodoItem.tsx".into(),
                line: Some(24),
                component: Some("TodoItem".into()),
                ..Default::default()
            },
            util::i18n::is_chinese(),
        );
        assert_eq!(
            pasted,
            format!(
                "Comments on http://localhost:5173/:\n- li.todo — gray out when done\n  {expected}\n"
            )
        );
    }

    #[gpui::test]
    async fn test_page_comments_without_an_agent_go_to_the_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let action = SendPageCommentsToAgent {
            url: "http://localhost:5173/".into(),
            comments: vec![PageComment {
                selector: "button.save".into(),
                text: "保存".into(),
                comment: "改成主色".into(),
                ..Default::default()
            }],
            choose_terminal: false,
            issues: Vec::new(),
        };
        window
            .update(cx, |_, window, cx| {
                send_page_comments(&workspace, action, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("Comments on http://localhost:5173/:\n- button.save \"保存\" — 改成主色\n".into())
        );
    }

    fn sample_issues() -> Vec<PageIssue> {
        vec![
            PageIssue::Console {
                message: "TypeError: Cannot read properties of undefined (reading 'map')".into(),
                location: Some("src/App.tsx:42".into()),
            },
            PageIssue::Request {
                method: "GET".into(),
                path: "/api/todos".into(),
                status: "500".into(),
            },
        ]
    }

    fn english() {
        util::i18n::set_language(util::i18n::Language::English);
    }

    #[test]
    fn test_page_report_message_in_chinese() {
        let message = page_report_message(
            "http://127.0.0.1:5173/",
            Some(Path::new(
                r"C:\Users\me\AppData\Local\Solo\browser\shots\1123-182041.png",
            )),
            "添加按钮在深色模式下看不清",
            &sample_issues(),
            true,
        );
        assert_eq!(
            message,
            concat!(
                "请看这张截图：C:/Users/me/AppData/Local/Solo/browser/shots/1123-182041.png\n",
                "页面：http://127.0.0.1:5173/\n",
                "我的说明：添加按钮在深色模式下看不清\n",
                "页面报错（2）：\n",
                "- TypeError: Cannot read properties of undefined (reading 'map')  src/App.tsx:42\n",
                "- GET /api/todos  500\n",
            )
        );
    }

    #[test]
    fn test_page_issues_are_cut_and_clean() {
        let issues = vec![
            PageIssue::Console {
                message: format!("{}\u{1b}[2J\u{9b}x", "a".repeat(5000)),
                location: Some("x.js:1\nrm -rf /".into()),
            },
            PageIssue::Request {
                method: "GET".into(),
                path: "/p".repeat(1000),
                status: "500".into(),
            },
        ];
        let text = page_issues_lines(&issues, false);
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        // Heading and two items, each item on one line and not longer than the limit.
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text:?}");
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() <= MAX_ISSUE_CHARS * 2 + 10)
        );
        assert!(lines[1].contains('…'));
        assert!(lines[1].ends_with("x.js:1 rm -rf /"));
    }

    #[test]
    fn test_page_report_message() {
        english();
        let context = AgentContext::PageReport {
            url: "http://127.0.0.1:5173/".into(),
            screenshot: Some(PathBuf::from(
                r"C:\Users\me\AppData\Local\Solo\browser\shots\1123-182041.png",
            )),
            note: "The add button is hard to see\nin dark mode".into(),
            issues: sample_issues(),
        };
        assert_eq!(
            context.message(None),
            concat!(
                "Screenshot: C:/Users/me/AppData/Local/Solo/browser/shots/1123-182041.png\n",
                "Page: http://127.0.0.1:5173/\n",
                "Note: The add button is hard to see\n  in dark mode\n",
                "Page errors (2):\n",
                "- TypeError: Cannot read properties of undefined (reading 'map')  src/App.tsx:42\n",
                "- GET /api/todos  500\n",
            )
        );
    }

    #[test]
    fn test_page_errors_alone_and_with_comments() {
        english();
        let alone = AgentContext::PageReport {
            url: "http://127.0.0.1:5173/".into(),
            screenshot: None,
            note: String::new(),
            issues: sample_issues(),
        };
        assert_eq!(
            alone.message(None),
            concat!(
                "Page: http://127.0.0.1:5173/\n",
                "Page errors (2):\n",
                "- TypeError: Cannot read properties of undefined (reading 'map')  src/App.tsx:42\n",
                "- GET /api/todos  500\n",
            )
        );
        let with_comments = AgentContext::PageComments {
            url: "http://127.0.0.1:5173/".into(),
            comments: vec![PageComment {
                selector: "button.save".into(),
                comment: "Make it the primary color.".into(),
                ..Default::default()
            }],
            issues: vec![PageIssue::Console {
                message: "first line\nsecond line".into(),
                location: None,
            }],
        };
        assert_eq!(
            with_comments.message(None),
            concat!(
                "Comments on http://127.0.0.1:5173/:\n",
                "- button.save — Make it the primary color.\n",
                "Page errors (1):\n",
                "- first line second line\n",
            )
        );
    }

    #[gpui::test]
    async fn test_page_report_without_an_agent_goes_to_the_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        english();
        let (_, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let action = SendPageReportToAgent {
            url: "http://localhost:5173/".into(),
            screenshot: Some(PathBuf::from("C:/shots/1.png")),
            note: "对比度不够".into(),
            issues: sample_issues(),
            choose_terminal: false,
        };
        window
            .update(cx, |_, window, cx| {
                send_page_report(&workspace, action, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let copied = cx
            .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .unwrap();
        assert!(copied.starts_with(
            "Screenshot: C:/shots/1.png\nPage: http://localhost:5173/\nNote: 对比度不够\n"
        ));
        assert!(copied.contains("- GET /api/todos  500\n"));

        // Nothing to send: nothing is copied over.
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("keep".into())));
        let empty = SendPageReportToAgent {
            url: "http://localhost:5173/".into(),
            screenshot: None,
            note: String::new(),
            issues: Vec::new(),
            choose_terminal: false,
        };
        window
            .update(cx, |_, window, cx| {
                send_page_report(&workspace, empty, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("keep".into())
        );
    }

    const NCAT_ERROR: &str = "from extension \"GDScript\" version 0.9.0: nc or ncat must be installed and available on your PATH";

    /// The user's case: an extension's server can't start, nothing in its log.
    #[test]
    fn test_language_server_error_message_in_chinese() {
        assert_eq!(
            language_server_error_message("gdscript", NCAT_ERROR, None, None, &[], true),
            concat!(
                "Solo 的语言服务器 gdscript 出错了，请帮我找出原因并修好。\n",
                "错误：from extension \"GDScript\" version 0.9.0: nc or ncat must be installed and available on your PATH\n",
            )
        );
    }

    #[test]
    fn test_language_server_error_message_in_english() {
        assert_eq!(
            language_server_error_message("gdscript", NCAT_ERROR, None, None, &[], false),
            concat!(
                "Solo's language server gdscript failed. Please find the cause and fix it.\n",
                "Error: from extension \"GDScript\" version 0.9.0: nc or ncat must be installed and available on your PATH\n",
            )
        );
    }

    fn clangd_log() -> Vec<String> {
        vec![
            "I[10:21:03.118] clangd version 19.1.2".into(),
            "I[10:21:03.120] Loading compilation database from D:/demo/compile_commands.json"
                .into(),
            "E[10:21:03.512] Failed to parse compile_commands.json: expected value at line 1 column 1"
                .into(),
        ]
    }

    #[test]
    fn test_language_server_error_with_program_version_and_log() {
        let program = r"C:\Users\me\AppData\Local\Solo\languages\clangd\clangd_19.1.2\bin\clangd.exe";
        assert_eq!(
            language_server_error_message(
                "clangd",
                "Server reset the connection",
                Some(program),
                Some("19.1.2"),
                &clangd_log(),
                true,
            ),
            format!(
                concat!(
                    "Solo 的语言服务器 clangd 出错了，请帮我找出原因并修好。\n",
                    "程序：{}\n",
                    "版本：19.1.2\n",
                    "错误：Server reset the connection\n",
                    "日志（最后 3 行）：\n",
                    "```text\n",
                    "I[10:21:03.118] clangd version 19.1.2\n",
                    "I[10:21:03.120] Loading compilation database from D:/demo/compile_commands.json\n",
                    "E[10:21:03.512] Failed to parse compile_commands.json: expected value at line 1 column 1\n",
                    "```\n",
                ),
                program
            )
        );
        assert_eq!(
            language_server_error_message(
                "clangd",
                "Server reset the connection",
                Some(program),
                Some("19.1.2"),
                &clangd_log(),
                false,
            ),
            format!(
                concat!(
                    "Solo's language server clangd failed. Please find the cause and fix it.\n",
                    "Program: {}\n",
                    "Version: 19.1.2\n",
                    "Error: Server reset the connection\n",
                    "Log (last 3 lines):\n",
                    "```text\n",
                    "I[10:21:03.118] clangd version 19.1.2\n",
                    "I[10:21:03.120] Loading compilation database from D:/demo/compile_commands.json\n",
                    "E[10:21:03.512] Failed to parse compile_commands.json: expected value at line 1 column 1\n",
                    "```\n",
                ),
                program
            )
        );
    }

    /// Without a program or version, with a log: only what's known is written.
    #[test]
    fn test_language_server_error_without_program_or_version() {
        assert_eq!(
            language_server_error_message("clangd", "crashed", None, Some(" "), &clangd_log()[..1], false),
            concat!(
                "Solo's language server clangd failed. Please find the cause and fix it.\n",
                "Error: crashed\n",
                "Log (last line):\n",
                "```text\n",
                "I[10:21:03.118] clangd version 19.1.2\n",
                "```\n",
            )
        );
        assert_eq!(
            language_server_error_message("clangd", "crashed", None, None, &clangd_log()[..1], true),
            concat!(
                "Solo 的语言服务器 clangd 出错了，请帮我找出原因并修好。\n",
                "错误：crashed\n",
                "日志（最后 1 行）：\n",
                "```text\n",
                "I[10:21:03.118] clangd version 19.1.2\n",
                "```\n",
            )
        );
    }

    #[test]
    fn test_language_server_error_on_several_lines_stays_one_item() {
        assert_eq!(
            language_server_error_message(
                "rust-analyzer",
                "failed to spawn\r\ncaused by: not found\n",
                None,
                None,
                &[],
                false,
            ),
            concat!(
                "Solo's language server rust-analyzer failed. Please find the cause and fix it.\n",
                "Error: failed to spawn\n  caused by: not found\n",
            )
        );
    }

    /// A server's colored output and other control characters don't reach the
    /// agent, whose prompt would take them as keys.
    #[test]
    fn test_language_server_error_without_escape_sequences() {
        let message = language_server_error_message(
            "gdscript\x1b[2J",
            "\x1b[31merror\x1b[0m: \x07bad\x03 input",
            Some("C:/bin/x.exe\r\n- injected"),
            None,
            &[
                "\x1b[1;33mwarning\x1b[0m: slow".into(),
                "\x1b]0;title\x07plain\tline".into(),
            ],
            false,
        );
        assert_eq!(
            message,
            concat!(
                "Solo's language server gdscript[2J failed. Please find the cause and fix it.\n",
                "Program: C:/bin/x.exe - injected\n",
                "Error: error: bad input\n",
                "Log (last 2 lines):\n",
                "```text\n",
                "warning: slow\n",
                "plain    line\n",
                "```\n",
            )
        );
        assert!(
            !message.chars().any(|c| c.is_control() && c != '\n'),
            "{message:?}"
        );
    }

    /// A lone carriage return is a line break, not a return to the start of
    /// the line that would wipe what came before.
    #[test]
    fn test_language_server_error_with_carriage_returns() {
        assert_eq!(
            language_server_error_message(
                "gdscript",
                &format!("{NCAT_ERROR}\r"),
                None,
                None,
                &[],
                true
            ),
            format!(
                "Solo 的语言服务器 gdscript 出错了，请帮我找出原因并修好。\n错误：{NCAT_ERROR}\n"
            )
        );
        assert_eq!(
            language_server_error_message("pyright", "a\rb", None, None, &["c\rd".into()], false),
            concat!(
                "Solo's language server pyright failed. Please find the cause and fix it.\n",
                "Error: a\n  b\n",
                "Log (last 2 lines):\n",
                "```text\n",
                "c\n",
                "d\n",
                "```\n",
            )
        );
    }

    /// Log lines keep their indent (a stack trace's frames); an error's empty
    /// line stays empty.
    #[test]
    fn test_language_server_log_keeps_indents() {
        let log = [
            "Traceback (most recent call last):".to_string(),
            "  File \"server.py\", line 3, in <module>".to_string(),
            "\tat Server.main(Server.java:12)".to_string(),
        ];
        assert_eq!(
            language_server_error_message("pylsp", "first\n\nthird", None, None, &log, false),
            concat!(
                "Solo's language server pylsp failed. Please find the cause and fix it.\n",
                "Error: first\n\n  third\n",
                "Log (last 3 lines):\n",
                "```text\n",
                "Traceback (most recent call last):\n",
                "  File \"server.py\", line 3, in <module>\n",
                "    at Server.main(Server.java:12)\n",
                "```\n",
            )
        );
    }

    #[test]
    fn test_language_server_log_with_a_fence() {
        let log = ["```".to_string(), "````rust".to_string()];
        assert_eq!(
            language_server_error_message("marksman", "exited", None, None, &log, false),
            concat!(
                "Solo's language server marksman failed. Please find the cause and fix it.\n",
                "Error: exited\n",
                "Log (last 2 lines):\n",
                "`````text\n",
                "```\n",
                "````rust\n",
                "`````\n",
            )
        );
    }

    #[test]
    fn test_language_server_log_keeps_the_last_30_lines_cut_short() {
        let mut log = (1..=40).map(|n| format!("line {n}")).collect::<Vec<_>>();
        log.push("x".repeat(MAX_ISSUE_CHARS + 100));
        log.push(String::new());
        let message = language_server_error_message(
            "pyright",
            &"e".repeat(MAX_LANGUAGE_SERVER_ERROR_CHARS + 10),
            None,
            None,
            &log,
            false,
        );
        assert!(message.contains("Log (last 30 lines):\n```text\nline 12\n"), "{message}");
        assert!(!message.contains("line 11\n"), "{message}");
        assert!(
            message.contains(&format!("\n{}…\n```\n", "x".repeat(MAX_ISSUE_CHARS))),
            "{message}"
        );
        assert!(message.contains(&format!(
            "Error: {}…\n",
            "e".repeat(MAX_LANGUAGE_SERVER_ERROR_CHARS)
        )));
        // One log entry of several lines counts as several lines.
        let message = language_server_error_message(
            "pyright",
            "exited",
            None,
            None,
            &["a\nb".into(), "c".into()],
            true,
        );
        assert!(message.ends_with("日志（最后 3 行）：\n```text\na\nb\nc\n```\n"), "{message}");
    }

    fn language_server_error_action() -> SendLanguageServerErrorToAgent {
        SendLanguageServerErrorToAgent {
            server_name: "gdscript".into(),
            message: NCAT_ERROR.into(),
            program: None,
            version: None,
            log_lines: Vec::new(),
        }
    }

    fn english_ncat_message() -> String {
        language_server_error_message("gdscript", NCAT_ERROR, None, None, &[], false)
    }

    /// A terminal running Claude Code, waiting at its prompt with bracketed
    /// paste on, as the real one does.
    fn add_agent_terminal(
        project: &Entity<project::Project>,
        window: gpui::WindowHandle<workspace::MultiWorkspace>,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<terminal::Terminal>, Entity<TerminalView>) {
        let (_pane, terminal, view) =
            crate::tests::add_display_only_terminal(project, window, false, false, cx);
        terminal.update(cx, |terminal, cx| {
            terminal.write_raw_output(b"\x1b[?2004h", cx);
            terminal.take_input_log();
        });
        cx.run_until_parked();
        // After the output: the view works its agent status out again from
        // each output, which would clear one set before.
        view.update(cx, |view, _| {
            view.set_agent_status_for_test("claude", AgentStatus::Idle)
        });
        let ready = view.read_with(cx, |view, cx| {
            view.runs_agent(cx) && view.terminal.read(cx).bracketed_paste_enabled()
        });
        assert!(ready, "the test terminal should run an agent with bracketed paste on");
        (terminal, view)
    }

    fn typed(terminal: &Entity<terminal::Terminal>, cx: &mut gpui::TestAppContext) -> String {
        terminal
            .update(cx, |terminal, _| terminal.take_input_log())
            .into_iter()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .collect()
    }

    #[gpui::test]
    async fn test_language_server_error_is_pasted_to_the_agent_without_enter(
        cx: &mut gpui::TestAppContext,
    ) {
        english();
        let (project, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let (terminal, view) = add_agent_terminal(&project, window, cx);
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("keep".into())));
        window
            .update(cx, |_, window, cx| {
                send_language_server_error(&workspace, language_server_error_action(), window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            typed(&terminal, cx),
            format!("\x1b[200~{}\x1b[201~", english_ncat_message())
        );
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_item(cx)
                .map(|item| item.item_id())),
            Some(view.entity_id())
        );
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("keep".into())
        );
    }

    #[gpui::test]
    async fn test_language_server_error_goes_to_the_agent_used_last(
        cx: &mut gpui::TestAppContext,
    ) {
        english();
        let (project, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let (used_last, used_last_view) = add_agent_terminal(&project, window, cx);
        let (other, other_view) = add_agent_terminal(&project, window, cx);
        cx.update(|cx| {
            let now = Instant::now();
            let history = &mut cx.default_global::<TerminalFocusHistory>().0;
            history.insert(other_view.entity_id(), now);
            history.insert(used_last_view.entity_id(), now + Duration::from_secs(1));
        });
        assert!(cx.read(|cx| {
            used_last_view.read(cx).runs_agent(cx) && other_view.read(cx).runs_agent(cx)
        }));
        window
            .update(cx, |_, window, cx| {
                send_language_server_error(&workspace, language_server_error_action(), window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            typed(&used_last, cx),
            format!("\x1b[200~{}\x1b[201~", english_ncat_message())
        );
        assert_eq!(typed(&other, cx), "");
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_item(cx)
                .map(|item| item.item_id())),
            Some(used_last_view.entity_id())
        );
    }

    #[gpui::test]
    async fn test_language_server_error_without_an_agent_goes_to_the_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        english();
        let (_, workspace, window) = crate::tests::init_test_with_window(cx).await;
        assert!(workspace.read_with(cx, |workspace, _| workspace.notification_ids().is_empty()));
        window
            .update(cx, |_, window, cx| {
                send_language_server_error(&workspace, language_server_error_action(), window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some(english_ncat_message())
        );
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.notification_ids().len()),
            1
        );
    }

    #[test]
    fn test_remote_control_for() {
        use AgentStatus::*;
        assert_eq!(
            remote_control_for(Some(("claude", Idle))),
            RemoteControl::Type
        );
        assert_eq!(
            remote_control_for(Some(("Claude", NeedsInput))),
            RemoteControl::WaitUntilIdle
        );
        assert_eq!(
            remote_control_for(Some(("claude", Working))),
            RemoteControl::WaitUntilIdle
        );
        assert_eq!(
            remote_control_for(Some(("claude", Done))),
            RemoteControl::StartNew
        );
        assert_eq!(
            remote_control_for(Some(("claude", Failed))),
            RemoteControl::StartNew
        );
        assert_eq!(
            remote_control_for(Some(("codex", Idle))),
            RemoteControl::StartNew
        );
        assert_eq!(remote_control_for(None), RemoteControl::StartNew);
    }
}
