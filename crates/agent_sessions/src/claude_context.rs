//! SOLO: how many tokens Claude Code's context holds: the model's limit, and
//! the auto-compact window within it, at which Claude Code compacts the
//! conversation. The rules are from code.claude.com/docs/en/model-config
//! ("Context window and auto-compaction") and /docs/en/settings ("Settings
//! precedence"), read 2027-01-01.
//!
//! The limit is the one Claude Code's hooks report, or else the documented
//! one. What sets the window, the first that does: the environment variable
//! (which the hook reports, since the agent's environment isn't Solo's), the
//! `--autocompact` flag, then the settings: managed, `--settings`, the
//! project's local and shared ones, the user's; in each, the model's own
//! size before the one for every model. Else it's `auto`. A running session
//! follows edits of its settings, but not of the models' own sizes
//! (`modelSettings`), which it reads when it starts ("When edits take
//! effect").

use std::{
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

use collections::HashMap;
use serde_json::Value;

use crate::{claude_code::read_small_file, is_network_path};

const MILLION: u64 = 1_000_000;
const TWO_HUNDRED_THOUSAND: u64 = 200_000;
/// What `auto` is on the models that take 1M tokens by default.
const AUTO_WINDOW: u64 = 400_000;
/// The smallest window Claude Code takes.
const MIN_WINDOW: u64 = 100_000;
/// The first version whose `auto` isn't the model's limit.
const AUTO_WINDOW_VERSION: (u32, u32, u32) = (2, 1, 334);
/// A reported limit outside this isn't one.
const REPORTED_LIMITS: std::ops::RangeInclusive<u64> = 1_000..=100_000_000;

/// The context limits of Claude's models without `[1m]`, by family and
/// version. Opus 4.6 and Sonnet 4.6 take 1M tokens only with it.
const CONTEXT_LIMITS: &[(&str, (u32, u32), u64)] = &[
    ("fable", (5, 2), MILLION),
    ("fable", (5, 1), MILLION),
    ("fable", (5, 0), MILLION),
    ("mythos", (5, 2), MILLION),
    ("mythos", (5, 1), MILLION),
    ("opus", (5, 6), MILLION),
    ("opus", (5, 5), MILLION),
    ("opus", (5, 0), MILLION),
    ("opus", (4, 8), MILLION),
    ("opus", (4, 7), MILLION),
    ("opus", (4, 6), TWO_HUNDRED_THOUSAND),
    ("opus", (4, 5), TWO_HUNDRED_THOUSAND),
    ("opus", (4, 1), TWO_HUNDRED_THOUSAND),
    ("opus", (4, 0), TWO_HUNDRED_THOUSAND),
    ("sonnet", (5, 6), MILLION),
    ("sonnet", (5, 5), MILLION),
    ("sonnet", (5, 0), MILLION),
    ("sonnet", (4, 6), TWO_HUNDRED_THOUSAND),
    ("sonnet", (4, 5), TWO_HUNDRED_THOUSAND),
    ("sonnet", (4, 0), TWO_HUNDRED_THOUSAND),
    ("haiku", (5, 5), MILLION),
    ("haiku", (4, 5), TWO_HUNDRED_THOUSAND),
];

/// A Claude model, from its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClaudeModel<'a> {
    family: &'a str,
    major: u32,
    minor: Option<u32>,
    /// Whether the id is Anthropic's own (`claude-opus-5-6`, maybe with a
    /// date) rather than a provider's (`us.anthropic.claude-opus-4-8-v1:0`).
    own_id: bool,
}

impl<'a> ClaudeModel<'a> {
    fn parse(model: &'a str) -> Option<Self> {
        let model = without_long_suffix(model);
        let start = model.find("claude-")?;
        let mut parts = model[start + "claude-".len()..].split(['-', '@', ':']);
        let family = parts
            .next()
            .filter(|family| !family.is_empty() && family.chars().all(|c| c.is_ascii_lowercase()))?;
        let number = |part: &str| {
            let is_number = part.len() <= 2 && part.chars().all(|c| c.is_ascii_digit());
            is_number.then(|| part.parse::<u32>().ok()).flatten()
        };
        let major = number(parts.next()?)?;
        let minor = parts.next().and_then(number);
        let parsed = Self {
            family,
            major,
            minor,
            own_id: false,
        };
        let own_id = model.strip_prefix(&parsed.id()).is_some_and(|rest| {
            let date = rest.strip_prefix('-').unwrap_or_default();
            rest.is_empty() || (date.len() == 8 && date.chars().all(|c| c.is_ascii_digit()))
        });
        Some(Self { own_id, ..parsed })
    }

    /// The id without what a date or a provider adds.
    fn id(&self) -> String {
        match self.minor {
            Some(minor) => format!("claude-{}-{}-{minor}", self.family, self.major),
            None => format!("claude-{}-{}", self.family, self.major),
        }
    }

    /// The documented limit: a version newer than the newest one listed of
    /// its family has that one's.
    fn limit(&self) -> Option<u64> {
        let version = (self.major, self.minor.unwrap_or(0));
        let name = self.family;
        let family = CONTEXT_LIMITS
            .iter()
            .filter(move |(family, ..)| *family == name);
        if let Some((.., limit)) = family.clone().find(|(_, listed, _)| *listed == version) {
            return Some(*limit);
        }
        let (_, newest, limit) = family.max_by_key(|(_, listed, _)| *listed)?;
        (version > *newest).then_some(*limit)
    }
}

const LONG_SUFFIX: &str = "[1m]";

fn without_long_suffix(model: &str) -> &str {
    model.strip_suffix(LONG_SUFFIX).unwrap_or(model)
}

/// The documented context limit of `model`, if its id tells.
fn documented_limit(model: &str) -> Option<u64> {
    if model.ends_with(LONG_SUFFIX) {
        return Some(MILLION);
    }
    ClaudeModel::parse(model)
        .filter(|model| model.own_id)?
        .limit()
}

/// Whether `model` takes 1M tokens without asking for it with `[1m]`.
fn takes_a_million_by_default(model: &str) -> bool {
    ClaudeModel::parse(model).and_then(|model| model.limit()) == Some(MILLION)
}

/// What a model's settings are kept under: its id without a date, a
/// provider's additions or `[1m]`.
fn settings_key(model: &str) -> String {
    match ClaudeModel::parse(model) {
        Some(model) => model.id(),
        None => without_long_suffix(model).to_string(),
    }
}

/// What a model's reported limit is kept under: `[1m]` counts only when the
/// model takes fewer tokens without it.
fn limit_key(model: &str) -> String {
    let mut key = settings_key(model);
    if model.ends_with(LONG_SUFFIX) && !takes_a_million_by_default(model) {
        key.push_str(LONG_SUFFIX);
    }
    key
}

/// A size for the auto-compact window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowSize {
    /// As Anthropic tunes it for the model.
    Auto,
    Tokens(u64),
}

/// `400000`, `400k` or `1M` in tokens, and whether it had a suffix.
fn parse_tokens(text: &str) -> Option<(u64, bool)> {
    let text = text.trim().to_ascii_lowercase();
    let (number, unit) = match text.strip_suffix('k') {
        Some(number) => (number, 1_000),
        None => match text.strip_suffix('m') {
            Some(number) => (number, MILLION),
            None => (text.as_str(), 1),
        },
    };
    if !number.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let tokens = number.parse::<u64>().ok()?.checked_mul(unit)?;
    Some((tokens, unit > 1))
}

impl WindowSize {
    /// As `--autocompact` takes it: `auto`, or a size of 100K tokens or
    /// more, in thousands when it's a bare number from 100 to 1000.
    fn from_flag(text: &str) -> Option<Self> {
        if text.trim().eq_ignore_ascii_case("auto") {
            return Some(Self::Auto);
        }
        let (tokens, has_unit) = parse_tokens(text)?;
        let tokens = if !has_unit && (100..=1_000).contains(&tokens) {
            tokens * 1_000
        } else {
            tokens
        };
        (tokens >= MIN_WINDOW).then_some(Self::Tokens(tokens))
    }

    /// As settings give it: a number of 100K tokens or more, or `"auto"`.
    fn from_setting(value: &Value) -> Option<Self> {
        if value.as_str() == Some("auto") {
            return Some(Self::Auto);
        }
        value
            .as_u64()
            .filter(|tokens| *tokens >= MIN_WINDOW)
            .map(Self::Tokens)
    }
}

/// What Claude Code's environment says about compacting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Environment {
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, in tokens.
    window: Option<u64>,
    /// `DISABLE_AUTO_COMPACT` or `DISABLE_COMPACT`.
    never_compacts: bool,
    /// `CLAUDE_CODE_DISABLE_1M_CONTEXT`.
    without_long_context: bool,
    /// `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`, which makes `auto` the model's
    /// limit.
    sets_percentage: bool,
}

/// What a hook of Claude Code reported about its context: the model in use
/// and its limit, when the hook's input had them, and what its environment
/// says about compacting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextReport {
    limit: Option<(String, u64)>,
    environment: Environment,
}

impl ContextReport {
    /// Parses the report's `<key>=<value>,...`. It comes from another
    /// program: what isn't known or isn't valid is left out.
    pub fn parse(fields: &str) -> Self {
        let mut report = Self::default();
        let mut model = None;
        let mut limit = None;
        let is_on = |value: &str| {
            ["1", "true", "yes", "on"]
                .iter()
                .any(|on| value.eq_ignore_ascii_case(on))
        };
        let environment = &mut report.environment;
        for (key, value) in fields.split(',').filter_map(|field| field.split_once('=')) {
            let value = value.trim();
            match key.trim() {
                "model" => model = Some(value).filter(|value| is_model_id(value)),
                "context_window_size" => {
                    limit = value
                        .parse::<u64>()
                        .ok()
                        .filter(|limit| REPORTED_LIMITS.contains(limit));
                }
                "auto_compact_window" => {
                    // Claude Code raises a smaller one to the minimum.
                    environment.window = parse_tokens(value)
                        .filter(|(tokens, _)| *tokens > 0)
                        .map(|(tokens, _)| tokens.max(MIN_WINDOW));
                }
                "disable_auto_compact" | "disable_compact" => {
                    environment.never_compacts |= is_on(value);
                }
                "disable_1m_context" => environment.without_long_context = is_on(value),
                "autocompact_pct_override" => {
                    environment.sets_percentage = value
                        .parse::<f64>()
                        .is_ok_and(|percentage| (1. ..=100.).contains(&percentage));
                }
                _ => {}
            }
        }
        report.limit = model.map(str::to_string).zip(limit);
        report
    }
}

/// Whether `model` can be a model's id: up to 128 ASCII letters, digits, `-`,
/// `_`, `.`, `:`, `@`, `/`, `[` or `]`.
fn is_model_id(model: &str) -> bool {
    (1..=128).contains(&model.len())
        && model.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@' | '/' | '[' | ']')
        })
}

/// How many models' limits are kept for a session: more than a session
/// switches between.
const MAX_REPORTED_MODELS: usize = 16;

/// What Claude Code's hooks have reported of one session's context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportedContext {
    /// By model, so that none counts for the model switched to.
    limits: HashMap<String, u64>,
    environment: Environment,
}

impl ReportedContext {
    pub fn add(&mut self, report: &ContextReport) {
        // Started again with 1M contexts turned on or off: the limits differ.
        if report.environment.without_long_context != self.environment.without_long_context {
            self.limits.clear();
        }
        self.environment = report.environment;
        if let Some((model, limit)) = &report.limit {
            let model = limit_key(model);
            if self.limits.len() >= MAX_REPORTED_MODELS && !self.limits.contains_key(&model) {
                self.limits.clear();
            }
            self.limits.insert(model, *limit);
        }
    }
}

/// How an agent was started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionLaunch {
    /// The arguments its program got; none when they aren't known.
    pub arguments: Vec<String>,
    pub working_directory: Option<PathBuf>,
    /// When it was started, if that's known: another start reads all of its
    /// settings again.
    pub started_at: Option<Instant>,
}

impl SessionLaunch {
    /// The value of the option `name` (`--name value` or `--name=value`), the
    /// last one given.
    fn option(&self, name: &str) -> Option<String> {
        let mut arguments = self
            .arguments
            .iter()
            .take_while(|argument| argument.as_str() != "--");
        let mut found = None;
        while let Some(argument) = arguments.next() {
            if argument == name {
                found = arguments.next().cloned();
            } else if let Some(value) = argument
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
            {
                found = Some(value.to_string());
            }
        }
        found
    }

    fn window_flag(&self) -> Option<WindowSize> {
        WindowSize::from_flag(&self.option("--autocompact")?)
    }
}

/// The arguments in a command line, after its program (see
/// [`split_command_line`]).
pub fn command_arguments(command: &str) -> Vec<String> {
    split_command_line(command).into_iter().skip(1).collect()
}

/// The words of a command line, up to where another command starts: split at
/// white space outside quotes, without the quotes. A backslash is itself, as
/// in Windows' paths.
pub fn split_command_line(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in command.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.get_or_insert_default().push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if matches!(c, ';' | '|' | '&') => break,
            None if c.is_whitespace() => words.extend(word.take()),
            None => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// What one of Claude Code's settings files says about compacting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactSettings {
    /// `autoCompactEnabled`.
    enabled: Option<bool>,
    /// `autoCompactWindow`, for every model.
    window: Option<WindowSize>,
    /// The models' own, in `modelSettings`.
    models: HashMap<String, WindowSize>,
}

impl CompactSettings {
    fn new(settings: &Value) -> Self {
        let window = |settings: &Value| {
            settings
                .get("autoCompactWindow")
                .and_then(WindowSize::from_setting)
        };
        Self {
            enabled: settings.get("autoCompactEnabled").and_then(Value::as_bool),
            window: window(settings),
            models: settings
                .get("modelSettings")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(model, settings)| Some((settings_key(model), window(settings)?)))
                .collect(),
        }
    }
}

/// Where some of Claude Code's settings are.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SettingsSource {
    /// Files read as one, a later one's values over an earlier one's.
    Files(Vec<PathBuf>),
    /// JSON given on the command line.
    Json(String),
}

impl SettingsSource {
    /// Whether it's `other`, though files may have been added to it since.
    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Files(paths), Self::Files(others)) => paths.first() == others.first(),
            _ => self == other,
        }
    }

    fn read(&self) -> Option<CompactSettings> {
        let parse = |text: &str| {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
                .ok()
                .filter(Value::is_object)
        };
        let settings = match self {
            Self::Files(paths) => paths
                .iter()
                .filter(|path| path.is_file())
                .filter_map(|path| parse(&read_small_file(path)?))
                .reduce(|mut merged, later| {
                    merge(&mut merged, later);
                    merged
                })?,
            Self::Json(text) => parse(text)?,
        };
        Some(CompactSettings::new(&settings))
    }
}

fn merge(into: &mut Value, later: Value) {
    match (into, later) {
        (Value::Object(into), Value::Object(later)) => {
            for (key, value) in later {
                merge(into.entry(key).or_insert(Value::Null), value);
            }
        }
        (into, later) => *into = later,
    }
}

/// When a file was written and how long it is, or `None` if it's not there.
type FileStamp = Option<(Option<SystemTime>, u64)>;

/// For how many reads after a command that saves settings the models' own
/// sizes are taken again: Claude Code may record the command before or after
/// it writes the file.
const READS_AFTER_COMMAND: usize = 10;

/// Reads the settings a Claude Code session goes by, again only once a file
/// changed. Blocks: run it in the background.
#[derive(Debug)]
pub(crate) struct SettingsReader {
    config_dir: Option<PathBuf>,
    managed_dir: PathBuf,
    /// Where the settings last read were, and the state of the files.
    last_read: Option<(Vec<SettingsSource>, Vec<FileStamp>)>,
    /// The models' own sizes in each source, as they were when the session
    /// was first seen or last ran a command that saves them: another
    /// session's `/autocompact` isn't for this one.
    model_windows: Vec<(SettingsSource, HashMap<String, WindowSize>)>,
    /// When the session they are of was started.
    started_at: Option<Instant>,
    /// See [`READS_AFTER_COMMAND`].
    reads_after_command: usize,
}

impl SettingsReader {
    /// For the session recorded in `transcript`,
    /// `<config dir>/projects/<project>/<session id>.jsonl`.
    pub fn new(transcript: &Path) -> Self {
        let config_dir = transcript
            .ancestors()
            .nth(2)
            .filter(|projects| projects.file_name().is_some_and(|name| name == "projects"))
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let managed_dir = if cfg!(windows) {
            r"C:\Program Files\ClaudeCode"
        } else if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode"
        } else {
            "/etc/claude-code"
        };
        Self {
            config_dir,
            managed_dir: managed_dir.into(),
            last_read: None,
            model_windows: Vec::new(),
            started_at: None,
            reads_after_command: 0,
        }
    }

    /// The settings, the highest precedence first, if they may have changed
    /// since they were last read. `ran_command`: since then, the session ran
    /// a command that saves settings.
    pub fn read_if_changed(
        &mut self,
        launch: &SessionLaunch,
        ran_command: bool,
    ) -> Option<Vec<CompactSettings>> {
        if launch.started_at != self.started_at {
            self.started_at = launch.started_at;
            self.model_windows.clear();
            self.last_read = None;
        }
        if ran_command {
            self.reads_after_command = READS_AFTER_COMMAND;
        }
        let takes_model_windows = self.reads_after_command > 0;
        self.reads_after_command = self.reads_after_command.saturating_sub(1);

        let sources = self.sources(launch);
        let stamps: Vec<FileStamp> = sources
            .iter()
            .flat_map(|source| match source {
                SettingsSource::Files(paths) => paths.as_slice(),
                SettingsSource::Json(_) => &[],
            })
            .map(|path| {
                let metadata = std::fs::metadata(path).ok()?;
                Some((metadata.modified().ok(), metadata.len()))
            })
            .collect();
        let read = Some((sources, stamps));
        if read == self.last_read && !ran_command {
            return None;
        }
        self.last_read = read;
        let (sources, _) = self.last_read.as_ref()?;
        let mut model_windows = Vec::new();
        let settings = sources
            .iter()
            .map(|source| {
                let mut settings = source.read().unwrap_or_default();
                if !takes_model_windows
                    && let Some((_, windows)) = self
                        .model_windows
                        .iter()
                        .find(|(known, _)| known.is_same(source))
                {
                    settings.models = windows.clone();
                }
                model_windows.push((source.clone(), settings.models.clone()));
                settings
            })
            .collect();
        self.model_windows = model_windows;
        Some(settings)
    }

    fn sources(&self, launch: &SessionLaunch) -> Vec<SettingsSource> {
        // A transcript that isn't in a config folder isn't of a session that
        // reads settings.
        let Some(config_dir) = &self.config_dir else {
            return Vec::new();
        };
        let file = |path: PathBuf| SettingsSource::Files(vec![path]);
        let working_directory = launch
            .working_directory
            .as_deref()
            .map(crate::claude_code::native_path)
            .filter(|directory| !is_network_path(directory));

        let mut managed = vec![self.managed_dir.join("managed-settings.json")];
        let mut parts: Vec<PathBuf> = std::fs::read_dir(self.managed_dir.join("managed-settings.d"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|extension| extension == "json")
                    && !path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            })
            .collect();
        parts.sort();
        managed.extend(parts);

        let mut sources = vec![SettingsSource::Files(managed)];
        if let Some(given) = launch.option("--settings") {
            if given.trim_start().starts_with('{') {
                sources.push(SettingsSource::Json(given));
            } else {
                let path = match &working_directory {
                    Some(directory) => directory.join(&given),
                    None => PathBuf::from(&given),
                };
                if path.is_absolute() && !is_network_path(&path) {
                    sources.push(file(path));
                }
            }
        }
        if let Some(directory) = &working_directory {
            // On Windows the local file is next to the shared one; elsewhere
            // it can be at the repository's root, which isn't looked for.
            let settings = directory.join(".claude");
            sources.push(file(settings.join("settings.local.json")));
            sources.push(file(settings.join("settings.json")));
        }
        sources.push(file(config_dir.join("settings.json")));
        sources
    }
}

/// Everything but the model and the context itself that decides how many
/// tokens the context holds.
#[derive(Clone, Debug, Default)]
pub(crate) struct ContextRules {
    reported: ReportedContext,
    /// `--autocompact`.
    flag: Option<WindowSize>,
    /// The highest precedence first.
    settings: Vec<CompactSettings>,
    /// Claude Code's version, as the transcript records it.
    version: Option<(u32, u32, u32)>,
}

impl ContextRules {
    pub fn set_reported(&mut self, reported: ReportedContext) {
        self.reported = reported;
    }

    pub fn add_report(&mut self, report: &ContextReport) {
        self.reported.add(report);
    }

    pub fn set_launch(&mut self, launch: &SessionLaunch) {
        self.flag = launch.window_flag();
    }

    pub fn set_settings(&mut self, settings: Vec<CompactSettings>) {
        self.settings = settings;
    }

    pub fn set_version(&mut self, version: &str) {
        let numbers: Vec<u32> = version
            .split('.')
            .map_while(|number| number.parse().ok())
            .collect();
        self.version = match numbers.as_slice() {
            [major, minor, patch] => Some((*major, *minor, *patch)),
            _ => None,
        };
    }

    /// How many tokens fit in the context of `model` before Claude Code
    /// compacts it, of which `used` are taken. A conversation can have a
    /// larger window than these rules tell (one resumed with more in it,
    /// say): once it's past the window, the model's limit. Past that too, or
    /// for a model whose limit isn't known, `None` rather than a wrong one.
    pub fn window(&self, model: &str, used: u64) -> Option<u64> {
        let limit = self.limit(model)?;
        let window = if self.compacts() {
            let window = match self.size(model) {
                WindowSize::Auto => self.auto_window(model, limit),
                WindowSize::Tokens(tokens) => tokens,
            };
            window.min(limit)
        } else {
            limit
        };
        [window, limit].into_iter().find(|tokens| used <= *tokens)
    }

    fn limit(&self, model: &str) -> Option<u64> {
        if let Some(limit) = self.reported.limits.get(&limit_key(model)) {
            return Some(*limit);
        }
        let limit = documented_limit(model)?;
        Some(if self.reported.environment.without_long_context {
            limit.min(TWO_HUNDRED_THOUSAND)
        } else {
            limit
        })
    }

    fn compacts(&self) -> bool {
        !self.reported.environment.never_compacts
            && self
                .settings
                .iter()
                .find_map(|settings| settings.enabled)
                .unwrap_or(true)
    }

    fn size(&self, model: &str) -> WindowSize {
        let model = settings_key(model);
        let in_settings = || {
            self.settings
                .iter()
                .find_map(|settings| settings.models.get(&model).copied().or(settings.window))
        };
        self.reported
            .environment
            .window
            .map(WindowSize::Tokens)
            .or(self.flag)
            .or_else(in_settings)
            .unwrap_or(WindowSize::Auto)
    }

    fn auto_window(&self, model: &str, limit: u64) -> u64 {
        let is_tuned = takes_a_million_by_default(model)
            && !self.reported.environment.sets_percentage
            && self
                .version
                .is_none_or(|version| version >= AUTO_WINDOW_VERSION);
        if is_tuned { AUTO_WINDOW } else { limit }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn environment(fields: &str) -> ReportedContext {
        let mut reported = ReportedContext::default();
        reported.add(&ContextReport::parse(fields));
        reported
    }

    fn launched(command: &str) -> SessionLaunch {
        SessionLaunch {
            arguments: command_arguments(command),
            ..Default::default()
        }
    }

    /// The rules with `environment` as a hook reports it, started with
    /// `command`, with `settings` (the highest precedence first).
    fn rules(environment_fields: &str, command: &str, settings: &[Value]) -> ContextRules {
        let mut rules = ContextRules::default();
        rules.set_reported(environment(environment_fields));
        rules.set_launch(&launched(command));
        rules.set_settings(settings.iter().map(CompactSettings::new).collect());
        rules
    }

    #[test]
    fn test_documented_limits() {
        for (model, limit) in [
            ("claude-opus-5-6", Some(MILLION)),
            ("claude-sonnet-5-6", Some(MILLION)),
            ("claude-fable-5-2", Some(MILLION)),
            ("claude-fable-5", Some(MILLION)),
            ("claude-mythos-5-2", Some(MILLION)),
            ("claude-haiku-5-5", Some(MILLION)),
            ("claude-opus-4-7", Some(MILLION)),
            // 1M only when asked for.
            ("claude-opus-4-6", Some(200_000)),
            ("claude-opus-4-6[1m]", Some(MILLION)),
            ("claude-sonnet-4-6", Some(200_000)),
            ("claude-sonnet-4-5", Some(200_000)),
            ("claude-sonnet-4-5[1m]", Some(MILLION)),
            ("claude-sonnet-4-5-20250929", Some(200_000)),
            ("claude-haiku-4-5-20251001", Some(200_000)),
            ("claude-sonnet-4-20250514", Some(200_000)),
            ("some-new-model[1m]", Some(MILLION)),
            // Newer than any listed of its family: as the newest.
            ("claude-opus-5-7", Some(MILLION)),
            ("claude-opus-6", Some(MILLION)),
            ("claude-haiku-5-6-20270301", Some(MILLION)),
            ("claude-mythos-6-1", Some(MILLION)),
            // Between or before those listed, or no such family: unknown.
            ("claude-opus-5-1", None),
            ("claude-mythos-5", None),
            ("claude-opus-3", None),
            ("claude-novel-5-6", None),
            ("some-new-model", None),
            // A gateway's names can mean anything.
            ("us.anthropic.claude-opus-4-8-v1:0", None),
            ("claude-opus-5-6-fast", None),
            ("claude-opus-+5", None),
            ("claude-", None),
            ("", None),
        ] {
            assert_eq!(documented_limit(model), limit, "{model}");
        }
    }

    #[test]
    fn test_auto_window() {
        let rules = ContextRules::default();
        for (model, window) in [
            ("claude-opus-5-6", Some(400_000)),
            ("claude-opus-5-6[1m]", Some(400_000)),
            ("claude-opus-5-7", Some(400_000)),
            ("claude-haiku-5-5", Some(400_000)),
            ("claude-sonnet-4-5", Some(200_000)),
            ("claude-sonnet-4-5[1m]", Some(MILLION)),
            ("claude-opus-4-6[1m]", Some(MILLION)),
            ("some-new-model", None),
        ] {
            assert_eq!(rules.window(model, 169_000), window, "{model}");
        }
        // More used than the window: the model's limit; more than that: none.
        assert_eq!(rules.window("claude-opus-5-6", 400_000), Some(400_000));
        assert_eq!(rules.window("claude-opus-5-6", 450_000), Some(MILLION));
        assert_eq!(rules.window("claude-opus-5-6", 1_000_001), None);
        assert_eq!(rules.window("claude-sonnet-4-5", 300_000), None);
    }

    /// Claude Code before 2.1.334 compacts at the model's limit by default.
    #[test]
    fn test_auto_window_by_version() {
        for (version, window) in [
            ("2.1.333", MILLION),
            ("2.1.334", 400_000),
            ("2.1.358", 400_000),
            ("3.0.0", 400_000),
            ("unknown", 400_000),
        ] {
            let mut rules = ContextRules::default();
            rules.set_version(version);
            assert_eq!(rules.window("claude-opus-5-6", 0), Some(window), "{version}");
        }
        // A window that's set is the same in any version.
        let mut rules = rules("", "claude --autocompact 300k", &[]);
        rules.set_version("2.1.333");
        assert_eq!(rules.window("claude-opus-5-6", 0), Some(300_000));
    }

    #[test]
    fn test_reported_limit_goes_before_the_documented_one() {
        let mut rules = ContextRules::default();
        let mut reported = ReportedContext::default();
        reported.add(&ContextReport::parse(
            "model=some-new-model,context_window_size=1000000",
        ));
        reported.add(&ContextReport::parse(
            "model=claude-sonnet-4-5-20250929,context_window_size=500000",
        ));
        reported.add(&ContextReport::parse(
            "model=claude-opus-5-6[1m],context_window_size=300000",
        ));
        rules.set_reported(reported.clone());
        // Not known to compact sooner by default.
        assert_eq!(rules.window("some-new-model", 0), Some(MILLION));
        assert_eq!(rules.window("claude-sonnet-4-5", 0), Some(500_000));
        assert_eq!(rules.window("claude-opus-5-6", 0), Some(300_000));
        // Other models, and the same with another limit, have no report.
        assert_eq!(rules.window("another-new-model", 0), None);
        assert_eq!(rules.window("claude-sonnet-4-5[1m]", 0), Some(MILLION));
        assert_eq!(rules.window("claude-sonnet-5-6", 0), Some(400_000));

        // With 1M contexts turned off since, what was reported before is old.
        reported.add(&ContextReport::parse("disable_1m_context=1"));
        rules.set_reported(reported);
        assert_eq!(rules.window("some-new-model", 0), None);
        assert_eq!(rules.window("claude-opus-5-6", 0), Some(200_000));
    }

    #[test]
    fn test_bad_reports_are_ignored() {
        for size in [
            "0",
            "-1",
            "999",
            "100000001",
            "99999999999999999999999",
            "1e6",
            "many",
            "",
        ] {
            let report = ContextReport::parse(&format!(
                "model=claude-opus-5-6,context_window_size={size}"
            ));
            assert_eq!(report, ContextReport::default(), "{size}");
        }
        for fields in [
            "",
            ",,=,",
            "context_window_size=1000000",
            "model=claude-opus-5-6",
            "model=my model,context_window_size=1000000",
            "model=,context_window_size=1000000",
            "auto_compact_window=0",
            "auto_compact_window=soon",
            "auto_compact_window=99999999999999999999k",
            "autocompact_pct_override=0",
            "autocompact_pct_override=101",
            "autocompact_pct_override=NaN",
            "disable_compact=0",
            "disable_auto_compact=no",
            "something_new=1",
        ] {
            assert_eq!(
                ContextReport::parse(fields),
                ContextReport::default(),
                "{fields}"
            );
        }
    }

    #[test]
    fn test_window_from_each_source() {
        let model = "claude-opus-5-6";
        let window = |environment: &str, command: &str, settings: &[Value]| {
            rules(environment, command, settings).window(model, 0)
        };
        // The environment.
        for (value, expected) in [
            ("300000", 300_000),
            ("300k", 300_000),
            ("1M", MILLION),
            // Raised to the minimum, and lowered to the model's limit.
            ("500", MIN_WINDOW),
            ("5000000", MILLION),
            // Not a size: what comes next counts.
            ("auto", 400_000),
            ("-5", 400_000),
        ] {
            assert_eq!(
                window(&format!("auto_compact_window={value}"), "claude", &[]),
                Some(expected),
                "{value}"
            );
        }
        // The flag.
        for (flag, expected) in [
            ("--autocompact 500k", 500_000),
            ("--autocompact=500k", 500_000),
            ("--autocompact 500", 500_000),
            ("--autocompact '200000'", 200_000),
            ("--autocompact 1M --resume", MILLION),
            ("--autocompact 1k --autocompact 300k; ls", 300_000),
            ("--autocompact 300k;", 300_000),
            ("--autocompact 300k&&ls", 300_000),
            ("--autocompact 2M", MILLION),
            ("--autocompact auto", 400_000),
            ("--autocompact 50k", 400_000),
            ("--autocompact", 400_000),
            ("--autocompact-later 300k", 400_000),
            ("-- --autocompact 300k", 400_000),
            ("; other --autocompact 300k", 400_000),
        ] {
            assert_eq!(
                window("", &format!("claude {flag}"), &[]),
                Some(expected),
                "{flag}"
            );
        }
        // Settings.
        for (settings, expected) in [
            (json!({ "autoCompactWindow": 300_000 }), 300_000),
            (json!({ "autoCompactWindow": 400_000 }), 400_000),
            (json!({ "autoCompactWindow": 5_000_000 }), MILLION),
            (json!({ "autoCompactWindow": "auto" }), 400_000),
            (json!({ "autoCompactWindow": 99_999 }), 400_000),
            (json!({ "autoCompactWindow": -300_000 }), 400_000),
            (json!({ "autoCompactWindow": "300000" }), 400_000),
            (json!({ "autoCompactWindow": null }), 400_000),
            (json!({ "modelSettings": [] }), 400_000),
            (
                json!({ "modelSettings": { "claude-opus-5-6": { "autoCompactWindow": 300_000 } } }),
                300_000,
            ),
            (
                json!({ "modelSettings": { "claude-opus-5-5": { "autoCompactWindow": 300_000 } } }),
                400_000,
            ),
            // The model's own goes before the one for every model.
            (
                json!({
                    "autoCompactWindow": 200_000,
                    "modelSettings": { "claude-opus-5-6[1m]": { "autoCompactWindow": 300_000 } },
                }),
                300_000,
            ),
            (
                json!({
                    "autoCompactWindow": 200_000,
                    "modelSettings": { "claude-opus-5-6": { "autoCompactWindow": "auto" } },
                }),
                400_000,
            ),
            (
                json!({
                    "autoCompactWindow": 200_000,
                    "modelSettings": { "claude-opus-5-6": { "autoCompactWindow": 1 } },
                }),
                200_000,
            ),
        ] {
            assert_eq!(
                window("", "claude", std::slice::from_ref(&settings)),
                Some(expected),
                "{settings}"
            );
        }
    }

    #[test]
    fn test_order_of_the_sources() {
        let environment = "auto_compact_window=150000";
        let flag = "claude --autocompact 250k";
        let managed = json!({ "autoCompactWindow": 350_000 });
        let user = json!({
            "modelSettings": { "claude-opus-5-6": { "autoCompactWindow": 450_000 } }
        });
        let both = [managed, user.clone()];
        for (rules, expected) in [
            (rules(environment, flag, &both), 150_000),
            (rules(environment, "claude", &both), 150_000),
            (rules("", flag, &both), 250_000),
            (rules("", "claude", &both), 350_000),
            (rules("", "claude", &[json!({}), user.clone()]), 450_000),
            // `auto` for one launch goes before the settings, too.
            (rules("", "claude --autocompact auto", &both), 400_000),
            (rules(environment, "claude", &[]), 150_000),
            (rules("", flag, std::slice::from_ref(&user)), 250_000),
        ] {
            assert_eq!(rules.window("claude-opus-5-6", 0), Some(expected));
        }
    }

    #[test]
    fn test_auto_compaction_off() {
        let window = 300_000;
        let settings = json!({ "autoCompactWindow": window });
        for off in [
            "disable_auto_compact=1",
            "disable_compact=true",
            "disable_auto_compact=0,disable_compact=YES",
        ] {
            assert_eq!(
                rules(off, "claude", std::slice::from_ref(&settings)).window("claude-opus-5-6", 0),
                Some(MILLION),
                "{off}"
            );
        }
        let off = json!({ "autoCompactEnabled": false, "autoCompactWindow": window });
        let on = json!({ "autoCompactEnabled": true });
        assert_eq!(
            rules("", "claude", std::slice::from_ref(&off)).window("claude-opus-5-6", 0),
            Some(MILLION)
        );
        // The settings that go first decide.
        assert_eq!(
            rules("", "claude", &[on.clone(), off.clone()]).window("claude-opus-5-6", 0),
            Some(window)
        );
        assert_eq!(
            rules("", "claude", &[off, on]).window("claude-opus-5-6", 0),
            Some(MILLION)
        );
        // A percentage to compact at counts from the model's limit.
        assert_eq!(
            rules("autocompact_pct_override=80", "claude", &[]).window("claude-opus-5-6", 0),
            Some(MILLION)
        );
    }

    #[test]
    fn test_settings_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let project = dir.path().join("my project");
        let managed = dir.path().join("managed");
        for directory in [
            config.join("projects").join("p"),
            project.join(".claude"),
            managed.join("managed-settings.d"),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let write = |path: PathBuf, text: &str| std::fs::write(path, text).unwrap();
        let transcript = config.join("projects").join("p").join("s.jsonl");
        let mut reader = SettingsReader::new(&transcript);
        reader.managed_dir = managed.clone();
        let launch = |command: &str| SessionLaunch {
            arguments: command_arguments(command),
            working_directory: Some(project.clone()),
            started_at: None,
        };
        let mut rules = ContextRules::default();
        let mut window = |command: &str| {
            let changed = reader.read_if_changed(&launch(command), false);
            let read = changed.is_some();
            if let Some(settings) = changed {
                rules.set_settings(settings);
            }
            (read, rules.window("claude-opus-5-6", 0))
        };

        // None there.
        assert_eq!(window("claude"), (true, Some(400_000)));
        assert_eq!(window("claude"), (false, Some(400_000)));

        // Each goes before those written before it.
        let user = config.join("settings.json");
        write(user.clone(), r#"{ "autoCompactWindow": 110000 }"#);
        assert_eq!(window("claude"), (true, Some(110_000)));
        assert_eq!(window("claude"), (false, Some(110_000)));
        let shared = project.join(".claude").join("settings.json");
        write(shared, "\u{feff}{ \"autoCompactWindow\": 120000 }");
        assert_eq!(window("claude"), (true, Some(120_000)));
        let local = project.join(".claude").join("settings.local.json");
        write(local.clone(), r#"{ "autoCompactWindow": 130000 }"#);
        assert_eq!(window("claude"), (true, Some(130_000)));
        write(
            project.join("given settings.json"),
            r#"{ "autoCompactWindow": 140000 }"#,
        );
        let given = r#"claude --settings "given settings.json""#;
        assert_eq!(window(given), (true, Some(140_000)));
        assert_eq!(
            window(r#"claude --settings '{"autoCompactWindow":145000}'"#),
            (true, Some(145_000))
        );
        let base = managed.join("managed-settings.json");
        write(base, r#"{ "autoCompactWindow": 150000 }"#);
        assert_eq!(window(given), (true, Some(150_000)));
        // Its parts go over it, in order; hidden ones and others don't count.
        let parts = managed.join("managed-settings.d");
        write(parts.join("20-b.json"), r#"{ "autoCompactWindow": 170000 }"#);
        write(parts.join("10-a.json"), r#"{ "autoCompactWindow": 160000 }"#);
        write(parts.join(".30.json"), r#"{ "autoCompactWindow": 180000 }"#);
        write(parts.join("40.txt"), r#"{ "autoCompactWindow": 190000 }"#);
        assert_eq!(window(given), (true, Some(170_000)));

        // Files that aren't settings are as if they weren't there.
        for name in ["10-a.json", "20-b.json"] {
            write(parts.join(name), "{ not json");
        }
        write(managed.join("managed-settings.json"), "[]");
        write(local, "");
        assert_eq!(window("claude"), (true, Some(120_000)));
        write(user, r#"{ "autoCompactWindow": 110001 } "#);
        assert_eq!(window("claude"), (true, Some(120_000)));
    }

    /// A transcript that isn't in a config folder doesn't make Solo read the
    /// settings of the user's Claude Code.
    #[test]
    fn test_no_settings_without_a_config_folder() {
        let dir = tempfile::tempdir().unwrap();
        let reader = SettingsReader::new(&dir.path().join("s.jsonl"));
        assert_eq!(reader.sources(&launched("claude")), Vec::new());
    }

    #[test]
    fn test_network_paths_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let reader = SettingsReader::new(&config.join("projects").join("p").join("s.jsonl"));
        for share in [
            r"\\server\share",
            "//server/share",
            r"/\server\share",
            r"\/server/share",
            r"\\?\UNC\server\share",
            r"//?/UNC/server/share",
        ] {
            let launch = SessionLaunch {
                arguments: vec!["--settings".to_string(), format!("{share}/settings.json")],
                working_directory: Some(PathBuf::from(share)),
                started_at: None,
            };
            let sources = reader.sources(&launch);
            assert_eq!(sources.len(), 2, "{share}: {sources:?}");
            assert_eq!(
                sources.last(),
                Some(&SettingsSource::Files(vec![config.join("settings.json")]))
            );
        }
    }

    /// Writes the user's settings in `config`, with a size for `model` alone.
    /// Each size has a length of its own, so that a write is seen even within
    /// the clock's resolution.
    fn write_model_window(config: &Path, model: &str, window: u64) {
        let settings = json!({ "modelSettings": { model: { "autoCompactWindow": window } } });
        let padding = " ".repeat((window / 100_000) as usize);
        std::fs::write(config.join("settings.json"), format!("{settings}{padding}")).unwrap();
    }

    /// A reader for a session in the config folder `config`.
    fn reader_in(config: &Path) -> SettingsReader {
        let mut reader = SettingsReader::new(&config.join("projects").join("p").join("s.jsonl"));
        reader.managed_dir = config.join("managed");
        reader
    }

    /// The model's own size is as the session read it when it started, until
    /// the session itself saves another; what's for every model follows edits.
    #[test]
    fn test_model_windows_are_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path();
        let model = "claude-opus-5-6";
        let mut reader = reader_in(config);
        let mut rules = ContextRules::default();
        let mut launch = SessionLaunch::default();
        let mut window = |launch: &SessionLaunch, ran_command: bool| {
            if let Some(settings) = reader.read_if_changed(launch, ran_command) {
                rules.set_settings(settings);
            }
            rules.window(model, 0)
        };
        write_model_window(config, model, 300_000);
        assert_eq!(window(&launch, false), Some(300_000));

        // Another session's command.
        write_model_window(config, model, 500_000);
        assert_eq!(window(&launch, false), Some(300_000));
        // Its own, recorded after the file was written, even long before.
        assert_eq!(window(&launch, true), Some(500_000));
        // Its own, recorded before the file is written.
        assert_eq!(window(&launch, true), Some(500_000));
        write_model_window(config, model, 600_000);
        assert_eq!(window(&launch, false), Some(600_000));
        // A while after it, the file is changed by others again.
        for _ in 0..READS_AFTER_COMMAND {
            assert_eq!(window(&launch, false), Some(600_000));
        }
        write_model_window(config, model, 700_000);
        assert_eq!(window(&launch, false), Some(600_000));

        // The size for every model is followed.
        std::fs::write(
            config.join("settings.json"),
            r#"{ "autoCompactEnabled": false }"#,
        )
        .unwrap();
        assert_eq!(window(&launch, false), Some(MILLION));

        // Started again: it reads them all.
        write_model_window(config, model, 800_000);
        assert_eq!(window(&launch, false), Some(600_000));
        launch.started_at = Some(Instant::now());
        assert_eq!(window(&launch, false), Some(800_000));
    }

    /// The settings given at launch are below the flag and the environment.
    #[test]
    fn test_settings_flag_with_the_other_sources() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path();
        std::fs::write(
            config.join("settings.json"),
            r#"{ "autoCompactWindow": 110000 }"#,
        )
        .unwrap();
        let given = r#"--settings '{ "autoCompactWindow": 145000 }'"#;
        for (command, environment_fields, expected) in [
            (format!("claude {given}"), "", 145_000),
            (format!("claude {given} --autocompact 250k"), "", 250_000),
            (format!("claude --autocompact 250k {given}"), "", 250_000),
            (
                format!("claude {given}"),
                "auto_compact_window=150000",
                150_000,
            ),
            (
                format!("claude {given} --autocompact 250k"),
                "auto_compact_window=150000",
                150_000,
            ),
        ] {
            let launch = launched(&command);
            let mut rules = ContextRules::default();
            rules.set_launch(&launch);
            rules.set_reported(environment(environment_fields));
            rules.set_settings(
                reader_in(config)
                    .read_if_changed(&launch, false)
                    .unwrap_or_default(),
            );
            assert_eq!(
                rules.window("claude-opus-5-6", 0),
                Some(expected),
                "{command} {environment_fields}"
            );
        }
    }

    #[test]
    fn test_command_arguments() {
        for (command, expected) in [
            ("claude", &[][..]),
            ("claude --resume  x", &["--resume", "x"][..]),
            (
                r#"claude --settings "D:\my cfg\s.json" 'a b'"#,
                &["--settings", r"D:\my cfg\s.json", "a b"][..],
            ),
            (r#"claude "" x"#, &["", "x"][..]),
            ("claude 'a;b' c; claude --autocompact 500k", &["a;b", "c"][..]),
            ("", &[][..]),
        ] {
            assert_eq!(command_arguments(command), expected, "{command}");
        }
    }

    /// However many models are reported, only so many are kept.
    #[test]
    fn test_reported_models_are_limited() {
        let mut reported = ReportedContext::default();
        for ix in 0..MAX_REPORTED_MODELS * 3 {
            reported.add(&ContextReport::parse(&format!(
                "model=model-{ix},context_window_size=500000"
            )));
            assert!(reported.limits.len() <= MAX_REPORTED_MODELS);
            assert!(reported.limits.contains_key(&format!("model-{ix}")));
        }
    }
}
