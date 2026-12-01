use std::path::PathBuf;

use collections::{HashMap, HashSet};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

use crate::{FontFamilyName, FontFeaturesContent, FontSize, FontWeightContent};

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct ProjectTerminalSettingsContent {
    /// What shell to use when opening a terminal.
    ///
    /// Default: system
    pub shell: Option<Shell>,
    /// What working directory to use when launching the terminal
    ///
    /// Default: current_project_directory
    pub working_directory: Option<WorkingDirectory>,
    /// Any key-value pairs added to this list will be added to the terminal's
    /// environment. Use `:` to separate multiple values.
    ///
    /// Default: {}
    pub env: Option<HashMap<String, String>>,
    /// Activates the python virtual environment, if one is found, in the
    /// terminal's working directory (as resolved by the working_directory
    /// setting). Set this to "off" to disable this behavior.
    ///
    /// Default: on
    pub detect_venv: Option<VenvSettings>,
    /// Whether to load Solo's shell integration into supported shells
    /// (PowerShell and bash) that run without custom arguments. It marks each
    /// command so the terminal can show command blocks.
    ///
    /// Default: true
    pub shell_integration: Option<bool>,
    /// Regexes used to identify paths for hyperlink navigation.
    ///
    /// Default:
    ///
    /// ```json
    /// {
    ///   "terminal": {
    ///     "path_hyperlink_regexes": [
    ///       // Python-style diagnostics
    ///       "File \"(?<path>[^\"]+)\", line (?<line>[0-9]+)",
    ///       // Common path syntax with optional line, column, description, trailing punctuation, or
    ///       // surrounding symbols or quotes
    ///       [
    ///         "(?x)",
    ///         "(?<path>",
    ///         "    (",
    ///         "        # multi-char path: first char (not opening delimiter, space, or box drawing char)",
    ///         "        [^({\\[<\"'`\\ \\u2500-\\u257F]",
    ///         "        # middle chars: non-space, and colon/paren only if not followed by digit/paren/space",
    ///         "        ([^\\ :(]|[:(][^0-9()\\ ])*",
    ///         "        # last char: not closing delimiter or colon",
    ///         "        [^()}\\]>\"'`.,;:\\ ]",
    ///         "    |",
    ///         "        # single-char path: not delimiter, punctuation, space, or box drawing char",
    ///         "        [^(){}\\[\\]<>\"'`.,;:\\ \\u2500-\\u257F]",
    ///         "    )",
    ///         "    # optional line/column suffix (included in path for PathWithPosition::parse_str)",
    ///         "    (:+[0-9]+(:[0-9]+)?|:?\\([0-9]+([,:]?[0-9]+)?\\))?",
    ///         ")"
    ///       ]
    ///     ]
    ///   }
    /// }
    /// ```
    ///
    /// Use `"..."` to add regexes without repeating Solo's defaults. In project
    /// settings, it extends the user or parent configuration value. Omit
    /// `"..."` to replace the inherited list. Set `[]` to clear it. Omitting this
    /// setting keeps the inherited list.
    ///
    /// ```json
    /// {
    ///   "terminal": {
    ///     "path_hyperlink_regexes": [
    ///       "\\s+(-->|:::|at) (?<link>(?<path>.+?))(:$|$)",
    ///       "\\s+(Compiling|Checking|Documenting) [^(]+\\((?<link>(?<path>.+))\\)",
    ///       "..."
    ///     ]
    ///   }
    /// }
    /// ```
    ///
    /// Inherited regexes are inserted at `"..."`, and duplicates keep their first
    /// occurrence. Regexes are duplicates when their text is identical after
    /// joining multiline entries with newlines.
    ///
    /// Each regex can be a single string or an array of strings joined with
    /// newlines. The marker is recognized only as a top-level string. To use
    /// `...` as a regex matching three characters, write `["..."]` as an entry.
    /// A `"..."` line inside a multiline entry is always regex text.
    ///
    /// The optional named capture `path` selects the hyperlink target. Without
    /// it, the entire match is the target. With `path`, `line` and `column`
    /// specify the position. Without a captured `line`, built-in suffix
    /// processing parses `line:column` and `(line,column)` variants. The optional
    /// `link` capture selects the clickable text, otherwise the entire match is
    /// clickable.
    ///
    /// Processing stops at the first regex that finds a path under the cursor;
    /// every regex runs until one does. Put more specific regexes
    /// before broader ones. Regexes use Rust's `regex` syntax. Invalid regexes
    /// are logged and ignored. The `path_hyperlink_timeout_ms` setting controls
    /// the discovery timeout. Setting it to `0` disables path hyperlinks.
    pub path_hyperlink_regexes: Option<PathHyperlinkRegexes>,
    /// Time for path hyperlink discovery on hover, in milliseconds. The
    /// regexes always all run on the hovered line; past this time, a path
    /// broken across lines isn't looked for. A click gets at least 100
    /// milliseconds.
    ///
    /// Default: 5
    pub path_hyperlink_timeout_ms: Option<u64>,
}

#[with_fallible_options]
#[derive(Clone, Debug, PartialEq, Default, Serialize, JsonSchema, MergeFrom)]
pub struct TerminalSettingsContent {
    #[serde(flatten)]
    pub project: ProjectTerminalSettingsContent,
    /// Sets the terminal's font size.
    ///
    /// If this option is not included,
    /// the terminal will default to matching the buffer's font size.
    pub font_size: Option<FontSize>,
    /// Sets the terminal's font family.
    ///
    /// If this option is not included,
    /// the terminal will default to matching the buffer's font family.
    pub font_family: Option<FontFamilyName>,

    /// Sets the terminal's font fallbacks.
    ///
    /// If this option is not included,
    /// the terminal will default to matching the buffer's font fallbacks.
    #[schemars(extend("uniqueItems" = true))]
    pub font_fallbacks: Option<Vec<FontFamilyName>>,

    /// Sets the terminal's line height.
    ///
    /// Default: comfortable
    pub line_height: Option<TerminalLineHeight>,
    pub font_features: Option<FontFeaturesContent>,
    /// Sets the terminal's font weight in CSS weight units 0-900.
    pub font_weight: Option<FontWeightContent>,
    /// Default cursor shape for the terminal.
    /// Can be "bar", "block", "underline", or "hollow".
    ///
    /// Default: "block"
    pub cursor_shape: Option<CursorShapeContent>,
    /// Sets the cursor blinking behavior in the terminal.
    ///
    /// Default: terminal_controlled
    pub blinking: Option<TerminalBlink>,
    /// Sets whether Alternate Scroll mode (code: ?1007) is active by default.
    /// Alternate Scroll mode converts mouse scroll events into up / down key
    /// presses when in the alternate screen (e.g. when running applications
    /// like vim or  less). The terminal can still set and unset this mode.
    ///
    /// Default: on
    pub alternate_scroll: Option<AlternateScroll>,
    /// Sets whether the option key behaves as the meta key.
    ///
    /// Default: false
    pub option_as_meta: Option<bool>,
    /// Whether or not selecting text in the terminal will automatically
    /// copy to the system clipboard.
    ///
    /// Default: false
    pub copy_on_select: Option<bool>,
    /// Whether to keep the text selection after copying it to the clipboard.
    ///
    /// Default: true
    pub keep_selection_on_copy: Option<bool>,
    /// Whether cmd-click (ctrl-click on Linux and Windows) opens hyperlinks even
    /// when the terminal application has enabled mouse reporting (e.g. vim with
    /// mouse=a, htop). When false, these clicks are forwarded to the application
    /// instead, and hyperlinks can still be opened with shift-cmd-click
    /// (shift-ctrl-click).
    ///
    /// Default: true
    pub open_links_in_mouse_mode: Option<bool>,
    /// Whether to show the terminal button in the status bar.
    ///
    /// Default: true
    pub button: Option<bool>,
    pub dock: Option<TerminalDockPosition>,
    /// Whether the terminal panel should open on startup.
    ///
    /// Default: false
    pub starts_open: Option<bool>,
    /// Whether the terminal panel should use flexible (proportional) sizing.
    ///
    /// Default: true
    pub flexible: Option<bool>,
    /// Default width when the terminal is docked to the left or right.
    ///
    /// Default: 640
    pub default_width: Option<crate::PixelSetting>,
    /// Default height when the terminal is docked to the bottom.
    ///
    /// Default: 320
    pub default_height: Option<crate::PixelSetting>,
    /// The maximum number of lines to keep in the scrollback history.
    /// Maximum allowed value is 100_000, all values above that will be treated as 100_000.
    /// 0 disables the scrolling.
    /// Existing terminals will not pick up this change until they are recreated.
    /// See <a href="https://github.com/alacritty/alacritty/blob/cb3a79dbf6472740daca8440d5166c1d4af5029e/extra/man/alacritty.5.scd?plain=1#L207-L213">Alacritty documentation</a> for more information.
    ///
    /// Default: 10_000
    pub max_scroll_history_lines: Option<usize>,
    /// The multiplier for scrolling with the mouse wheel.
    ///
    /// Default: 1.0
    pub scroll_multiplier: Option<f32>,
    /// Toolbar related settings
    pub toolbar: Option<TerminalToolbarContent>,
    /// Scrollbar-related settings
    pub scrollbar: Option<ScrollbarSettingsContent>,
    /// The minimum APCA perceptual contrast between foreground and background colors.
    ///
    /// APCA (Accessible Perceptual Contrast Algorithm) is more accurate than WCAG 2.x,
    /// especially for dark mode. Values range from 0 to 106.
    ///
    /// Based on APCA Readability Criterion (ARC) Bronze Simple Mode:
    /// https://readtech.org/ARC/tests/bronze-simple-mode/
    /// - 0: No contrast adjustment
    /// - 45: Minimum for large fluent text (36px+)
    /// - 60: Minimum for other content text
    /// - 75: Minimum for body text
    /// - 90: Preferred for body text
    ///
    /// Default: 45
    #[serde(serialize_with = "crate::serialize_optional_f32_with_two_decimal_places")]
    pub minimum_contrast: Option<f32>,
    /// Whether to show a badge on the terminal panel icon with the count of open terminals.
    ///
    /// Default: false
    pub show_count_badge: Option<bool>,
    /// What to do when the `BEL` character (`\a`) is printed to terminal.
    ///
    /// Default: "system"
    pub bell: Option<TerminalBell>,
    /// Whether to type commands in an editor at the bottom of the terminal
    /// while the shell waits at its prompt, with completions and history
    /// suggestions. Needs shell integration.
    ///
    /// Default: true
    pub input_editor: Option<bool>,
    /// Whether shells with Solo's integration show a compact prompt (the
    /// directory name and an arrow) while the input editor is on, since the
    /// input editor already shows the full path and git branch.
    ///
    /// Default: true
    pub compact_prompt: Option<bool>,
    /// Whether the input editor opens completions as you type (after a short
    /// pause), rather than only on Tab.
    ///
    /// Default: true
    pub completions_as_you_type: Option<bool>,
    /// Which agent CLI turns a `# request` in the input editor into a
    /// command: "auto" (Claude Code if installed, else Codex),
    /// "claude_code" or "codex".
    ///
    /// Default: "auto"
    pub ai_command_agent: Option<AiCommandAgent>,
    /// The model Claude Code generates commands with (`--model`).
    ///
    /// Default: "haiku"
    pub ai_command_claude_model: Option<String>,
    /// The model Codex generates commands with (`--model`); empty uses
    /// Codex's own default.
    ///
    /// Default: ""
    pub ai_command_codex_model: Option<String>,
    /// Whether a `# request` also sends the last failed command and the end
    /// of its output, so "# fix that error" works.
    ///
    /// Default: true
    pub ai_command_include_last_failure: Option<bool>,
    /// Whether file paths and URLs in the terminal are underlined on hover
    /// and open with a plain click, rather than only with ctrl/cmd held.
    ///
    /// Default: true
    pub open_links_on_click: Option<bool>,
    /// When clicking a link shows a small menu of what to do with it
    /// instead of opening it: "auto" for the links Solo doesn't open
    /// itself (external web addresses, files Solo can't open, a file name
    /// several files have, a file only another project tab has), "always"
    /// for every link, "never" for none. Ctrl+click does the menu's first
    /// item, except that a file Solo can't open is only shown in File
    /// Explorer, never given to a program (which may run it). With "never", a click resolves its link on its
    /// own, without waiting for the hover to have found it.
    ///
    /// Default: "auto"
    pub link_menu: Option<TerminalLinkMenu>,
    /// Show a desktop notification when a command that ran at least this many
    /// seconds finishes while Solo is in the background. 0 turns it off.
    ///
    /// Default: 10
    pub notify_long_commands_after_seconds: Option<u64>,
    /// Whether programs in the terminal can show desktop notifications (with
    /// OSC 9 or OSC 777) while Solo is in the background.
    ///
    /// Default: true
    pub program_notifications: Option<bool>,
    /// Whether to show a desktop notification when an AI agent in the
    /// terminal needs your input (a permission or a question, or it rang the
    /// bell) while Solo is in the background.
    ///
    /// Default: true
    pub agent_input_notifications: Option<bool>,
    /// Whether to show a desktop notification when an AI agent in the
    /// terminal stops working while Solo is in the background.
    ///
    /// Default: false
    pub agent_stopped_notifications: Option<bool>,
    /// Whether to check the pull requests of agent tasks with gh (GitHub's
    /// CLI) every few minutes while Solo runs: their checks, reviews and
    /// comments show on the agent board, and a desktop notification says when
    /// something needs you.
    ///
    /// Default: true
    pub check_pull_requests: Option<bool>,
    /// Whether to paste new failed checks and comments of a task's pull
    /// request into its agent when the agent is idle (without pressing Enter).
    ///
    /// Default: false
    pub auto_send_pr_feedback: Option<bool>,
    /// Whether terminals show their previous contents and command blocks
    /// again when Solo restarts. The contents are saved in Solo's data
    /// directory. Terminals are reopened either way.
    ///
    /// Default: false
    pub restore_contents: Option<bool>,
    /// Programs to treat as AI agents, besides the built-in ones (claude,
    /// codex, gemini, aider, ...): their tab shows whether they're working,
    /// waiting for you, done or failed.
    ///
    /// Default: []
    pub agent_commands: Option<Vec<String>>,
    /// Whether Claude Code started in a terminal with shell integration
    /// reports what it's doing (working, waiting for you, idle) through hooks
    /// Solo adds for that session with `claude --settings`, instead of Solo
    /// guessing from its output. Your own settings and hooks still apply.
    /// Takes effect in new terminals.
    ///
    /// Default: true
    pub claude_code_hooks: Option<bool>,
    /// SOLO: Whether Claude Code started in a terminal with shell integration
    /// gets one more instruction, with `claude --append-system-prompt`: when it
    /// cites code, write every location as `path:line`, never a bare `:line`,
    /// so Solo's links open the right file. Needs `claude_code_hooks`, whose
    /// `claude` wrapper adds it. Takes effect in new terminals.
    ///
    /// Default: false
    pub claude_code_cite_paths: Option<bool>,
    /// Whether Codex started in a terminal with shell integration reports
    /// what it's doing through hooks Solo adds for that session with
    /// `codex -c hooks...`, so its turns can be reviewed like Claude Code's.
    /// Codex asks once whether to trust them. Your own config and hooks still
    /// apply. Takes effect in new terminals.
    ///
    /// Default: true
    pub codex_hooks: Option<bool>,
    /// SOLO: Whether Codex's hooks (`codex_hooks`) also report the files each
    /// `apply_patch` edits. Solo already knows them from the telemetry it has
    /// Codex send it, so this is only needed when that telemetry doesn't
    /// come to Solo: when your own Codex config sets up `[otel]`. Codex waits
    /// for the hook after every patch; on Windows it starts PowerShell for
    /// it, which adds about a second to each. Takes effect in new terminals.
    ///
    /// Default: false
    pub codex_edit_hooks: Option<bool>,
    /// Whether GitHub Copilot CLI started in a terminal with shell
    /// integration reports what it's doing through hooks in a plugin Solo
    /// loads for that session with `copilot --plugin-dir`, so its turns can be
    /// reviewed like Claude Code's. Takes effect in new terminals.
    ///
    /// Default: true
    pub copilot_hooks: Option<bool>,
    /// Whether OpenCode started in a terminal with shell integration reports
    /// what it's doing through a plugin Solo loads for that session (with
    /// `OPENCODE_CLI_CONFIG_CONTENT` for OpenCode 2, `OPENCODE_CONFIG_DIR` for
    /// OpenCode 1), so its turns can be reviewed like Claude Code's. Nothing
    /// is written to OpenCode's own config. Takes effect in new terminals.
    ///
    /// Default: true
    pub opencode_hooks: Option<bool>,
    /// SOLO: Whether agents started in a terminal with shell integration can
    /// ask Solo's language servers about the terminal's workspace (find
    /// symbols, go to definitions, find references, read diagnostics),
    /// through a read-only MCP server Solo adds for that session: to Claude
    /// Code with `claude --mcp-config`, to Codex with `codex -c
    /// mcp_servers...`. Your own config still applies. Takes effect in new
    /// terminals.
    ///
    /// Default: true
    pub ide_tools: Option<bool>,
    /// Whether Pi, oh-my-pi, Kilo Code CLI, Gemini CLI and Qwen Code started
    /// in a terminal with shell integration report what they're doing, for
    /// that session only: Pi and oh-my-pi through an extension Solo loads
    /// with `-e`, Kilo through a plugin folder in `KILO_CONFIG_DIR`, Gemini
    /// CLI and Qwen Code through hooks in a system defaults settings file of
    /// Solo's (`GEMINI_CLI_SYSTEM_DEFAULTS_PATH`,
    /// `QWEN_CODE_SYSTEM_DEFAULTS_PATH`), which they add to your own hooks.
    /// Nothing is written to the agents' config. Takes effect in new
    /// terminals.
    ///
    /// Default: true
    pub more_agent_hooks: Option<bool>,
    /// Agents that read status hooks only from your own config file, whose
    /// config Solo may add its hooks to: "kimi" (Kimi Code CLI,
    /// `~/.kimi-code/config.toml`) and "mastracode" (`~/.mastracode/hooks.json`).
    /// Solo backs the file up first (`<file>.solo-backup`) and marks its
    /// entries; taking an agent off the list removes them and nothing else.
    /// The hooks do nothing outside Solo's terminals. Take the agents off
    /// the list before uninstalling Solo.
    ///
    /// Default: []
    pub global_agent_hooks: Option<Vec<String>>,
    /// On Windows, terminals run their shell in a small background process
    /// (`solo-terminal-host`). When Solo restarts for an update, or even
    /// crashes, terminals that are running a command or an agent keep
    /// running there, and Solo connects to them again when it reopens them.
    /// This setting is about quitting Solo (Quit, closing its last window):
    /// when false, quitting asks first (see `confirm_close`) and then ends
    /// the agents and commands; when true, they keep running, as after an
    /// update.
    ///
    /// Default: false
    pub keep_running_on_quit: Option<bool>,
    /// When to ask before closing a terminal (its tab, its window or Solo)
    /// would end the program running in it.
    ///
    /// Default: "agents"
    pub confirm_close: Option<TerminalConfirmClose>,
    /// Whether the project panel, file finder and project search follow the
    /// active terminal's working directory: they narrow to the git repository
    /// it's in (or the directory itself outside a repository), switching when
    /// another terminal becomes active or the shell shows its prompt in a new
    /// directory.
    ///
    /// Default: true
    pub follow_working_directory: Option<bool>,
    /// The command "New Agent Task" runs in the new task's terminal, in the
    /// task's git worktree.
    ///
    /// Default: "claude"
    pub agent_task_command: Option<String>,
    /// What agents in Solo's terminals can do with `solo-cli agent`: list
    /// terminals, wait for agents and read their answers, open files and
    /// reviews, and (with "full") send agents prompts and start agent tasks.
    ///
    /// Default: "full"
    pub agent_control: Option<AgentControl>,
    /// Whether Claude Code and Codex in Solo's terminals are told about
    /// `solo-cli agent` (unless `agent_control` is "off"): Solo's IDE tools
    /// mention it to agents (so Claude Code isn't told with `ide_tools`
    /// off), and Codex also gets it as developer instructions, unless its
    /// own config, an administrator's or a project's `.codex/config.toml`
    /// (from the folder the terminal starts in up) has some. Takes effect in
    /// new terminals.
    ///
    /// Default: true
    pub agent_cli_prompt: Option<bool>,
    /// Where an agent's token and context usage shows: "always", in a thin
    /// bar at the bottom of its terminal and as a context percentage on its
    /// tab, or "tooltip", only in its tab's tooltip.
    ///
    /// Default: "always"
    pub agent_usage_display: Option<AgentUsageDisplay>,
}

crate::fallible_options::flattened_deserialize!(TerminalSettingsContent {
    sections: { project },
    options: {
        font_size, font_family, font_fallbacks, line_height, font_features, font_weight,
        cursor_shape, blinking, alternate_scroll, option_as_meta, copy_on_select,
        keep_selection_on_copy, open_links_in_mouse_mode, button, dock, starts_open, flexible,
        default_width, default_height, max_scroll_history_lines, scroll_multiplier, toolbar,
        scrollbar, minimum_contrast, show_count_badge, bell,
        input_editor, compact_prompt, completions_as_you_type, ai_command_agent,
        ai_command_claude_model, ai_command_codex_model, ai_command_include_last_failure,
        open_links_on_click, link_menu,
        notify_long_commands_after_seconds, program_notifications, agent_input_notifications,
        agent_stopped_notifications, check_pull_requests, auto_send_pr_feedback, restore_contents,
        agent_commands, claude_code_hooks, claude_code_cite_paths, codex_hooks, codex_edit_hooks, copilot_hooks, opencode_hooks, ide_tools, more_agent_hooks, global_agent_hooks, keep_running_on_quit, follow_working_directory, confirm_close,
        agent_task_command, agent_control, agent_cli_prompt, agent_usage_display,
    },
    defaults: {},
});

/// Shell configuration to open the terminal with.
#[derive(
    Clone,
    Debug,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::EnumDiscriminants,
)]
#[strum_discriminants(derive(strum::VariantArray, strum::VariantNames, strum::FromRepr))]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    /// Use the system's default terminal configuration in /etc/passwd
    #[default]
    System,
    /// Use a specific program with no arguments.
    Program(String),
    /// Use a specific program with arguments.
    WithArguments {
        /// The program to run.
        program: String,
        /// The arguments to pass to the program.
        args: Vec<String>,
        /// An optional string to override the title of the terminal tab
        title_override: Option<String>,
    },
}

#[derive(
    Clone,
    Debug,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::EnumDiscriminants,
)]
#[strum_discriminants(derive(strum::VariantArray, strum::VariantNames, strum::FromRepr))]
#[serde(rename_all = "snake_case")]
pub enum WorkingDirectory {
    /// Use the current file's directory, falling back to the project directory,
    /// then the first project in the workspace.
    CurrentFileDirectory,
    /// Use the current file's project directory. Fallback to the
    /// first project directory strategy if unsuccessful.
    CurrentProjectDirectory,
    /// Use the first project in this workspace's directory. Fallback to using
    /// this platform's home directory.
    FirstProjectDirectory,
    /// Always use this platform's home directory (if it can be found).
    AlwaysHome,
    /// Always use a specific directory. This value will be shell expanded.
    /// If this path is not a valid directory the terminal will default to
    /// this platform's home directory  (if it can be found).
    Always { directory: String },
}

#[with_fallible_options]
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq, Default,
)]
pub struct ScrollbarSettingsContent {
    /// When to show the scrollbar in the terminal.
    ///
    /// Default: inherits editor scrollbar settings
    pub show: Option<ShowScrollbar>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, JsonSchema, MergeFrom, Default)]
#[serde(rename_all = "snake_case")]
pub enum TerminalLineHeight {
    /// Use a line height that's comfortable for reading, 1.618
    #[default]
    Comfortable,
    /// Use a standard line height, 1.3. This option is useful for TUIs,
    /// particularly if they use box characters
    Standard,
    /// Use a custom line height.
    Custom(#[serde(serialize_with = "crate::serialize_f32_with_two_decimal_places")] f32),
}

impl TerminalLineHeight {
    pub fn value(&self) -> f32 {
        match self {
            TerminalLineHeight::Comfortable => 1.618,
            TerminalLineHeight::Standard => 1.3,
            TerminalLineHeight::Custom(line_height) => f32::max(*line_height, 1.),
        }
    }
}

/// When to show the scrollbar.
///
/// Default: auto
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    PartialEq,
    Eq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum ShowScrollbar {
    /// Show the scrollbar if there's important information or
    /// follow the system's configured behavior.
    #[default]
    Auto,
    /// Match the system's configured behavior.
    System,
    /// Always show the scrollbar.
    Always,
    /// Never show the scrollbar.
    Never,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
// todo() -> combine with CursorShape
pub enum CursorShapeContent {
    /// Cursor is a block like `█`.
    #[default]
    Block,
    /// Cursor is an underscore like `_`.
    Underline,
    /// Cursor is a vertical bar like `⎸`.
    Bar,
    /// Cursor is a hollow box like `▯`.
    Hollow,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum TerminalBlink {
    /// Never blink the cursor, ignoring the terminal mode.
    Off,
    /// Default the cursor blink to off, but allow the terminal to
    /// set blinking.
    TerminalControlled,
    /// Always blink the cursor, ignoring the terminal mode.
    On,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AlternateScroll {
    On,
    Off,
}

// Toolbar related settings
#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
pub struct TerminalToolbarContent {
    /// Whether to display the terminal title in breadcrumbs inside the terminal pane.
    /// Only shown if the terminal title is not empty.
    ///
    /// The shell running in the terminal needs to be configured to emit the title.
    /// Example: `echo -e "\e]2;New Title\007";`
    ///
    /// Default: true
    pub breadcrumbs: Option<bool>,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum TerminalBell {
    /// Play an OS-specific alert sound.
    #[default]
    System,
    /// Do not play any sound.
    Off,
}

/// SOLO: when to ask before closing a terminal ends the program running in it.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentControl {
    /// Everything, sending prompts and starting tasks included.
    #[default]
    Full,
    /// Looking only: no sending prompts or starting tasks.
    ReadOnly,
    /// Nothing.
    Off,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum TerminalConfirmClose {
    /// Only when an AI agent is running (see `agent_commands`).
    #[default]
    Agents,
    /// When any command is running, an AI agent or not.
    Commands,
    /// Never ask.
    Never,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentUsageDisplay {
    /// A bar at the bottom of the agent's terminal, and the context used on
    /// its tab.
    #[default]
    Always,
    /// Only in the tab's tooltip.
    Tooltip,
}

/// SOLO: when clicking a link in the terminal shows a menu.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum TerminalLinkMenu {
    /// For the links Solo doesn't open itself.
    #[default]
    #[strum(serialize = "Auto")]
    Auto,
    /// For every link.
    #[strum(serialize = "Every Link")]
    Always,
    /// For none: links open as before.
    #[strum(serialize = "Never")]
    Never,
}

/// SOLO: the agent CLI that generates commands from `# requests`.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AiCommandAgent {
    /// Claude Code if it's installed, else Codex.
    #[default]
    Auto,
    ClaudeCode,
    Codex,
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom,
)]
#[serde(rename_all = "snake_case")]
pub enum CondaManager {
    /// Automatically detect the conda manager
    #[default]
    Auto,
    /// Use conda
    Conda,
    /// Use mamba
    Mamba,
    /// Use micromamba
    Micromamba,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub enum VenvSettings {
    #[default]
    Off,
    On {
        /// Default directories to search for virtual environments, relative
        /// to the current working directory. We recommend overriding this
        /// in your project's settings, rather than globally.
        activate_script: Option<ActivateScript>,
        venv_name: Option<String>,
        directories: Option<Vec<PathBuf>>,
        /// Preferred Conda manager to use when activating Conda environments.
        ///
        /// Default: auto
        conda_manager: Option<CondaManager>,
    },
}
#[with_fallible_options]
pub struct VenvSettingsContent<'a> {
    pub activate_script: ActivateScript,
    pub venv_name: &'a str,
    pub directories: &'a [PathBuf],
    pub conda_manager: CondaManager,
}

impl VenvSettings {
    pub fn as_option(&self) -> Option<VenvSettingsContent<'_>> {
        match self {
            VenvSettings::Off => None,
            VenvSettings::On {
                activate_script,
                venv_name,
                directories,
                conda_manager,
            } => Some(VenvSettingsContent {
                activate_script: activate_script.unwrap_or(ActivateScript::Default),
                venv_name: venv_name.as_deref().unwrap_or(""),
                directories: directories.as_deref().unwrap_or(&[]),
                conda_manager: conda_manager.unwrap_or(CondaManager::Auto),
            }),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(transparent)]
pub struct PathHyperlinkRegexes(pub Vec<PathHyperlinkRegex>);

impl crate::merge_from::MergeFrom for PathHyperlinkRegexes {
    fn merge_from(&mut self, other: &Self) {
        let inherited = std::mem::take(&mut self.0);
        let mut seen = HashSet::default();
        self.0 = other
            .0
            .iter()
            .flat_map(|entry| {
                if entry.is_rest() {
                    inherited.as_slice()
                } else {
                    std::slice::from_ref(entry)
                }
            })
            .filter(|entry| {
                let regex = match entry {
                    PathHyperlinkRegex::SingleLine(regex) => regex.clone(),
                    PathHyperlinkRegex::MultiLine(lines) => lines.join("\n"),
                };
                // Project layers can still contain an unresolved marker, which must
                // not collapse with the literal regex written as ["..."]
                seen.insert((entry.is_rest(), regex))
            })
            .cloned()
            .collect();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, JsonSchema, MergeFrom)]
#[serde(untagged)]
pub enum PathHyperlinkRegex {
    SingleLine(String),
    MultiLine(Vec<String>),
}

impl PathHyperlinkRegex {
    fn is_rest(&self) -> bool {
        matches!(self, Self::SingleLine(regex) if regex == crate::SplicingVec::REST)
    }
}

#[derive(
    Copy,
    Clone,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    PartialEq,
    Eq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum TerminalDockPosition {
    Left,
    Bottom,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub enum ActivateScript {
    #[default]
    Default,
    Csh,
    Fish,
    Nushell,
    PowerShell,
    Pyenv,
}

#[cfg(test)]
mod test {
    use serde_json::json;

    use crate::{PathHyperlinkRegexes, ProjectSettingsContent, Shell, merge_from::MergeFrom};

    #[test]
    fn test_path_hyperlink_regexes_preserve_entry_forms() -> anyhow::Result<()> {
        let entries = json!([
            "...",
            ["..."],
            ["(?x)", "# comment", "...", "(?<path>file)"],
            "first\nsecond",
            ["first", "second"]
        ]);
        let regexes: PathHyperlinkRegexes = serde_json::from_value(entries.clone())?;
        assert_eq!(serde_json::to_value(regexes)?, entries);
        Ok(())
    }

    #[test]
    fn test_path_hyperlink_regexes_merge_preserves_first_representation() -> anyhow::Result<()> {
        let mut regexes: PathHyperlinkRegexes = serde_json::from_value(json!([
            "...",
            ["..."],
            "first\nsecond",
            ["(?x)", "# comment", "(?<path>file)"]
        ]))?;
        regexes.merge_from(&serde_json::from_value(json!([
            ["first", "second"],
            "...",
            "(?x)\n# comment\n(?<path>file)",
            "..."
        ]))?);
        assert_eq!(
            serde_json::to_value(regexes)?,
            json!([
                ["first", "second"],
                "...",
                ["..."],
                ["(?x)", "# comment", "(?<path>file)"]
            ])
        );
        Ok(())
    }

    #[test]
    #[ignore]
    fn test_project_settings() {
        let project_content =
            json!({"terminal": {"shell": {"program": "/bin/project"}}, "option_as_meta": true});

        let _user_content =
            json!({"terminal": {"shell": {"program": "/bin/user"}}, "option_as_meta": false});

        let project_settings =
            serde_json::from_value::<ProjectSettingsContent>(project_content).unwrap();

        assert_eq!(
            project_settings.terminal.unwrap().shell,
            Some(Shell::Program("/bin/project".to_owned()))
        );
    }
}
