//! SOLO: the files the agent in a terminal read or changed in the session it
//! is running, from the records the session keeps in memory (never read again
//! from disk): the `file_path` of its Read, Write and Edit calls and the
//! files its commands read (`cat -n a.cpp`, `sed -n 1,20p a.cpp`,
//! `Get-Content a.cpp`, `grep -n x a.cpp`). They tell which file a link means
//! when the name alone doesn't (see [`crate::terminal_path_like_target`]).

use agent_sessions::{SessionState, ToolKind};
use gpui::App;
use util::paths::normalize_lexically;
use workspace::path_link::same_file_path;
use std::path::{Path, PathBuf};

use crate::TerminalView;

/// How many of the session's latest tool calls are looked at.
const MAX_RECENT_CALLS: usize = 300;
/// How many files are kept, latest first, before they're checked to exist.
pub(crate) const MAX_TOUCHED_FILES: usize = 100;
/// How many existing files are tried for a link's name.
pub(crate) const MAX_EXISTING_FILES: usize = 20;

impl TerminalView {
    /// The files the agent in this terminal touched in this session, latest
    /// first and not yet checked to exist. Nothing without a session, or for
    /// a project on another computer (the files are this one's). Relative
    /// paths are taken from where the agent works, else from
    /// `working_directory` (the terminal's folder at the link).
    pub(crate) fn session_files(
        &self,
        working_directory: Option<&Path>,
        cx: &App,
    ) -> Vec<PathBuf> {
        let Some(session) = self.agent_session() else {
            return Vec::new();
        };
        let is_local = self
            .project
            .upgrade()
            .is_some_and(|project| project.read(cx).is_local());
        if !is_local {
            return Vec::new();
        }
        let agent_directory = self.agent_working_directory(cx);
        let directory = agent_directory.as_deref().or(working_directory);
        let state = session.read(cx).state();
        // Hovering asks on every mouse move over a link: the calls are read
        // again only when the session recorded more, or the folder changed.
        let key = (session.entity_id(), state.tool_calls.len(), directory.map(Path::to_path_buf));
        let mut cache = self.agent_session.touched_files.borrow_mut();
        if let Some(cached) = cache.as_ref().filter(|cached| cached.key == key) {
            return cached.files.clone();
        }
        let files = touched_files(state, directory);
        *cache = Some(TouchedFilesCache {
            key,
            files: files.clone(),
        });
        files
    }
}

/// The files of the last [`TerminalView::session_files`], and what they were
/// taken from.
pub(crate) struct TouchedFilesCache {
    key: (gpui::EntityId, usize, Option<PathBuf>),
    files: Vec<PathBuf>,
}

/// The files the session's tool calls read or changed, latest first, without
/// repeats. Relative paths are taken from `working_directory`, as far as a
/// command's own `cd` doesn't move it.
pub(crate) fn touched_files(
    state: &SessionState,
    working_directory: Option<&Path>,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let add = |files: &mut Vec<PathBuf>, path: PathBuf| {
        // A path on the network, or a device, isn't touched to find out what
        // it is: looking can hang.
        if terminal::path_is_on_network(&path.to_string_lossy()) {
            return;
        }
        if !files.iter().any(|file| same_file_path(file, &path)) {
            files.push(path);
        }
    };
    for call in state.tool_calls.iter().rev().take(MAX_RECENT_CALLS) {
        match call.kind {
            ToolKind::Read | ToolKind::Write | ToolKind::Edit => {
                if let Some(path) = call
                    .file_path
                    .as_deref()
                    .and_then(|path| absolute(path, working_directory))
                {
                    add(&mut files, path);
                }
            }
            ToolKind::Execute => {
                if let Some(command) = &call.command {
                    // A command lists its files in the order it reads them;
                    // the one written last is the latest.
                    for path in files_read_by(command, working_directory)
                        .into_iter()
                        .rev()
                    {
                        add(&mut files, path);
                    }
                }
            }
            _ => {}
        }
        if files.len() >= MAX_TOUCHED_FILES {
            break;
        }
    }
    files
}

fn absolute(path: &Path, working_directory: Option<&Path>) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        working_directory?.join(path)
    };
    normalize_lexically(&path).ok()
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Separator,
}

/// Splits a command into words and the separators between commands
/// (`&&`, `||`, `;`, `|`, `&`, new lines). Quotes group; a backslash is just
/// a character, as in a Windows path.
fn tokenize(command: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    let finish = |tokens: &mut Vec<Token>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            tokens.push(Token::Word(std::mem::take(word)));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match quote {
            Some(open) => {
                if c == open {
                    quote = None;
                } else {
                    word.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                c if c.is_whitespace() && c != '\n' && c != '\r' => {
                    finish(&mut tokens, &mut word, &mut in_word)
                }
                '\n' | '\r' | ';' | '|' | '&' => {
                    finish(&mut tokens, &mut word, &mut in_word);
                    if tokens.last() != Some(&Token::Separator) {
                        tokens.push(Token::Separator);
                    }
                }
                c => {
                    word.push(c);
                    in_word = true;
                }
            },
        }
    }
    finish(&mut tokens, &mut word, &mut in_word);
    tokens
}

/// The commands that read the files they're given.
#[derive(Clone, Copy, PartialEq)]
enum Reader {
    /// `cat`, `head`, `tail`, `Get-Content`, ...: every argument is a file.
    Files,
    /// `sed`: the first argument is the script, unless `-e` gave it.
    Sed,
    /// `grep`, `rg`: the first argument is the pattern, unless `-e` gave it.
    Search,
    /// `Get-Content`, `type`: `-Path` and `-LiteralPath` name files too (as
    /// the arguments they're followed by).
    PowerShell,
}

fn reader(program: &str) -> Option<Reader> {
    match program {
        "cat" | "head" | "tail" | "nl" | "less" | "more" | "bat" | "tac" => Some(Reader::Files),
        "type" | "get-content" | "gc" => Some(Reader::PowerShell),
        "sed" => Some(Reader::Sed),
        "grep" | "egrep" | "fgrep" | "rg" => Some(Reader::Search),
        _ => None,
    }
}

/// The flags of `reader` that are followed by their value.
fn takes_value(reader: Reader, program: &str, flag: &str) -> bool {
    match reader {
        Reader::Files => match program {
            "head" | "tail" => matches!(flag, "-n" | "-c" | "--lines" | "--bytes"),
            _ => false,
        },
        Reader::Sed => matches!(
            flag,
            "-e" | "-f" | "--expression" | "--file" | "-l" | "--line-length"
        ),
        Reader::Search => matches!(
            flag,
            "-e" | "-f"
                | "-m"
                | "-A"
                | "-B"
                | "-C"
                | "-g"
                | "-t"
                | "--regexp"
                | "--file"
                | "--max-count"
                | "--after-context"
                | "--before-context"
                | "--context"
                | "--glob"
                | "--type"
                | "--max-depth"
                | "--include"
                | "--exclude"
        ),
        Reader::PowerShell => matches!(
            flag.to_ascii_lowercase().as_str(),
            "-totalcount"
                | "-tail"
                | "-head"
                | "-first"
                | "-last"
                | "-skip"
                | "-readcount"
                | "-encoding"
                | "-delimiter"
                | "-filter"
                | "-include"
                | "-exclude"
                | "-stream"
        ),
    }
}

/// The files the commands in `command` read, in the order written, relative
/// ones taken from `working_directory` or the directory a `cd` before them
/// went to. A file it names that can't be told (a pattern, a variable, no
/// directory to take it from) is left out.
pub(crate) fn files_read_by(command: &str, working_directory: Option<&Path>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut directory = working_directory.map(Path::to_path_buf);
    let mut words: Vec<String> = Vec::new();
    let tokens = tokenize(command);
    for token in tokens.into_iter().chain(std::iter::once(Token::Separator)) {
        match token {
            Token::Word(word) => words.push(word),
            Token::Separator => {
                read_in_segment(&words, &mut directory, &mut files);
                words.clear();
            }
        }
    }
    files
}

fn read_in_segment(words: &[String], directory: &mut Option<PathBuf>, files: &mut Vec<PathBuf>) {
    // Redirections (`> out`, `2>&1`) and leading assignments aren't the
    // command's arguments.
    let mut arguments: Vec<&str> = Vec::new();
    let mut skip_next = false;
    for word in words {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        let digits_trimmed = word.trim_start_matches(|c: char| c.is_ascii_digit());
        if digits_trimmed.starts_with('>') || digits_trimmed.starts_with('<') {
            skip_next = digits_trimmed == ">" || digits_trimmed == ">>" || digits_trimmed == "<";
            continue;
        }
        arguments.push(word);
    }
    while arguments.first().is_some_and(|word| {
        word.split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
    }) {
        arguments.remove(0);
    }
    let Some(first) = arguments.first() else {
        return;
    };
    let first = first.trim_start_matches('(');
    let program = program_name(first);
    let rest = &arguments[1..];
    if matches!(
        program.as_str(),
        "cd" | "chdir" | "pushd" | "popd" | "set-location" | "sl" | "push-location"
            | "pop-location"
    ) {
        let target = rest.iter().find(|word| {
            let word = word.to_ascii_lowercase();
            !matches!(word.as_str(), "/d" | "-path" | "-literalpath")
        });
        // A folder that can't be told (`~`, `$VAR`, `cd -`, a bare `cd`,
        // `popd`) leaves no directory to take a relative path from: it isn't
        // guessed.
        *directory = target.and_then(|target| resolve(target, directory.as_deref()));
        return;
    }
    let Some(reader) = reader(&program) else {
        return;
    };
    let mut positional: Vec<&str> = Vec::new();
    let mut script_given = false;
    let mut index = 0;
    while index < rest.len() {
        let word = rest[index];
        index += 1;
        if word == "--" {
            positional.extend(rest[index..].iter().copied());
            break;
        }
        if word.len() > 1 && word.starts_with('-') {
            let (flag, has_value) = match word.split_once('=') {
                Some((flag, _)) => (flag, true),
                None => (word, false),
            };
            if matches!(flag, "-e" | "-f" | "--expression" | "--regexp" | "--file")
                && matches!(reader, Reader::Sed | Reader::Search)
            {
                script_given = true;
            }
            if !has_value && takes_value(reader, &program, flag) {
                index += 1;
            }
            continue;
        }
        positional.push(word);
    }
    let skipped = match reader {
        Reader::Sed | Reader::Search if !script_given => 1,
        _ => 0,
    };
    for word in positional.into_iter().skip(skipped) {
        if let Some(path) = resolve(word, directory.as_deref()) {
            files.push(path);
        }
    }
}

/// The lowercased name of the program in a command's first word, without its
/// folder and extension.
fn program_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.to_ascii_lowercase();
    match name.rsplit_once('.') {
        Some((stem, "exe" | "cmd" | "bat" | "ps1")) => stem.to_string(),
        _ => name,
    }
}

/// The path a command's word names, `None` for what isn't a plain path.
fn resolve(word: &str, directory: Option<&Path>) -> Option<PathBuf> {
    if word.is_empty()
        || word == "-"
        || word.starts_with('~')
        || word.contains(['*', '?', '$', '`', '<', '>', '{', '}', '%'])
        || word.contains("://")
    {
        return None;
    }
    let path = git_bash_drive(word).unwrap_or_else(|| PathBuf::from(word));
    let path = if path.is_absolute() || (cfg!(windows) && path.has_root()) {
        path
    } else {
        directory?.join(path)
    };
    normalize_lexically(&path).ok()
}

/// `/d/solo/a.rs` of Git Bash as `D:\solo\a.rs`, on Windows.
fn git_bash_drive(word: &str) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let rest = word.strip_prefix('/')?;
    let mut chars = rest.chars();
    let drive = chars.next().filter(|c| c.is_ascii_alphabetic())?;
    let after = chars.as_str();
    if !after.is_empty() && !after.starts_with('/') {
        return None;
    }
    Some(PathBuf::from(format!(
        "{}:{}",
        drive.to_ascii_uppercase(),
        if after.is_empty() { "\\" } else { after }
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(command: &str) -> Vec<String> {
        files_read_by(command, Some(&base()))
            .into_iter()
            .map(|path| {
                path.strip_prefix(base())
                    .map(|rest| rest.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
            })
            .collect()
    }

    fn base() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\work")
        } else {
            PathBuf::from("/work")
        }
    }

    #[test]
    fn test_files_read_by_commands() {
        assert_eq!(read("cat -n b.cpp"), ["b.cpp"]);
        assert_eq!(read("sed -n '200,210p' src/b.cpp"), ["src/b.cpp"]);
        assert_eq!(read("sed -n -e '1p' a.cpp b.cpp"), ["a.cpp", "b.cpp"]);
        assert_eq!(read("head -n 20 a.cpp && tail -5 b.cpp"), ["a.cpp", "b.cpp"]);
        assert_eq!(read("grep -n destroy_child src/b.cpp c.cpp"), ["src/b.cpp", "c.cpp"]);
        assert_eq!(read("grep -n -e one -e two b.cpp"), ["b.cpp"]);
        assert_eq!(read("rg -n \"a b\" b.cpp"), ["b.cpp"]);
        assert_eq!(
            read("Get-Content -Path b.cpp -TotalCount 40"),
            ["b.cpp"]
        );
        assert_eq!(read("Get-Content b.cpp | Select-Object -First 5"), ["b.cpp"]);
        assert_eq!(read("cat a.cpp | grep foo"), ["a.cpp"]);
        assert_eq!(read("cat b.cpp > out.txt 2>&1"), ["b.cpp"]);
        assert_eq!(read("LC_ALL=C cat b.cpp"), ["b.cpp"]);
        // Not reads, or not plain files.
        assert!(read("cargo build").is_empty());
        assert!(read("cat *.cpp").is_empty());
        assert!(read("cat $FILE").is_empty());
        assert!(read("grep -rn destroy_child").is_empty());
    }

    #[test]
    fn test_cd_before_a_read() {
        let other = if cfg!(windows) { r"C:\other" } else { "/other" };
        let files = files_read_by(&format!("cd {other} && cat b.cpp; cat c.cpp"), None);
        assert_eq!(files, [Path::new(other).join("b.cpp"), Path::new(other).join("c.cpp")]);
        // Nothing to take a relative file from.
        assert!(files_read_by("cat b.cpp", None).is_empty());
        assert_eq!(read("cd sub && cat b.cpp"), ["sub/b.cpp"]);
        assert_eq!(read("Set-Location sub; Get-Content b.cpp"), ["sub/b.cpp"]);
        assert_eq!(read("cd /d sub && type b.cpp"), ["sub/b.cpp"]);
    }

    #[test]
    fn test_files_the_tools_touched_come_latest_first() {
        use agent_sessions::{AgentKind, SessionState, ToolCall};
        let call = |id: &str, kind, file: Option<&str>, command: Option<&str>| ToolCall {
            id: id.to_string(),
            name: "x".to_string(),
            kind,
            file_path: file.map(PathBuf::from),
            command: command.map(str::to_string),
            description: None,
            input: serde_json::Value::Null,
            timestamp: None,
            sidechain: false,
            outcome: None,
        };
        let mut state = SessionState::new(AgentKind::ClaudeCode);
        let absolute = |name: &str| base().join(name);
        state.tool_calls = vec![
            call("1", ToolKind::Read, Some(absolute("a.cpp").to_str().unwrap()), None),
            call("2", ToolKind::Edit, Some(absolute("b.cpp").to_str().unwrap()), None),
            call("3", ToolKind::Execute, None, Some("cat -n a.cpp")),
            call("4", ToolKind::Search, None, Some("cat c.cpp")),
            call("5", ToolKind::Write, Some("rel.cpp"), None),
        ];
        let files = touched_files(&state, Some(&base()));
        assert_eq!(
            files,
            [absolute("rel.cpp"), absolute("a.cpp"), absolute("b.cpp")]
        );
        assert_eq!(
            touched_files(&state, None),
            [absolute("b.cpp"), absolute("a.cpp")]
        );
    }

    // A folder `cd` goes to that can't be told leaves no directory to take a
    // relative path from: the file isn't guessed.
    #[test]
    fn test_cd_that_cant_be_followed_drops_relative_files() {
        for command in [
            "cd ~ && cat b.cpp",
            "cd $PROJECT && cat b.cpp",
            "cd - && cat b.cpp",
            "cd && cat b.cpp",
            "pushd sub; popd; cat b.cpp",
            "Set-Location $env:USERPROFILE; Get-Content b.cpp",
        ] {
            assert!(read(command).is_empty(), "{command}");
        }
        // An absolute file is still known.
        let absolute = base().join("b.cpp");
        let files = files_read_by(
            &format!("cd ~ && cat {}", absolute.display()),
            Some(&base()),
        );
        assert_eq!(files, [absolute]);
    }

    // `..` and `.` are taken out, so the path is the one a worktree has.
    #[test]
    fn test_paths_are_normalized() {
        assert_eq!(read("cd sub && cat ../b.cpp"), ["b.cpp"]);
        assert_eq!(read("cd .. && cat b.cpp").len(), 1);
        assert_eq!(
            files_read_by("cd .. && cat b.cpp", Some(&base().join("sub"))),
            [base().join("b.cpp")]
        );
        assert_eq!(read("cat ./a/../b.cpp"), ["b.cpp"]);
        let state = state_with(vec![tool_call(
            ToolKind::Read,
            Some(base().join("sub").join("..").join("b.cpp")),
            None,
        )]);
        assert_eq!(touched_files(&state, None), [base().join("b.cpp")]);
    }

    // A path on the network or a device isn't kept: looking at it can hang.
    #[test]
    fn test_network_paths_are_dropped() {
        let state = state_with(
            [
                r"\\server\share\a.cpp",
                "//server/share/b.cpp",
                r"\\.\pipe\c",
                r"\\?\UNC\server\share\d.cpp",
            ]
            .map(|path| tool_call(ToolKind::Edit, Some(PathBuf::from(path)), None))
            .into(),
        );
        assert!(touched_files(&state, None).is_empty());
        let state = state_with(vec![tool_call(
            ToolKind::Execute,
            None,
            Some(r"cat \\server\share\a.cpp".to_string()),
        )]);
        assert!(touched_files(&state, Some(&base())).is_empty());
    }

    fn tool_call(
        kind: agent_sessions::ToolKind,
        file: Option<PathBuf>,
        command: Option<String>,
    ) -> agent_sessions::ToolCall {
        agent_sessions::ToolCall {
            id: "id".to_string(),
            name: "x".to_string(),
            kind,
            file_path: file,
            command,
            description: None,
            input: serde_json::Value::Null,
            timestamp: None,
            sidechain: false,
            outcome: None,
        }
    }

    fn state_with(calls: Vec<agent_sessions::ToolCall>) -> agent_sessions::SessionState {
        let mut state = agent_sessions::SessionState::new(agent_sessions::AgentKind::ClaudeCode);
        state.tool_calls = calls;
        state
    }
}
