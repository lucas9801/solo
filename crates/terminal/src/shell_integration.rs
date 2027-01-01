//! Shell integration: the shell marks its prompts and commands with OSC 133 and
//! reports its working directory with OSC 7, which lets the terminal split its
//! output into command blocks. Scripts are provided for PowerShell, bash, zsh
//! and fish.
//!
//! The marks are forwarded by the vendored `alacritty_terminal` as
//! [`AlacShellMark`]s, each with the scrollback row it arrived on.

use collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alacritty_terminal::event::ShellMark as AlacShellMark;
use serde::{Deserialize, Serialize};
use util::shell::Shell;

pub(crate) const POWERSHELL_SCRIPT: &str = include_str!("shell_integration/powershell.ps1");
pub(crate) const BASH_SCRIPT: &str = include_str!("shell_integration/bash.sh");
const FISH_SCRIPT: &str = include_str!("shell_integration/fish.fish");
const ZSH_SCRIPT: &str = include_str!("shell_integration/zsh/integration.zsh");
const CLAUDE_HOOK_POWERSHELL: &str = include_str!("shell_integration/claude_hook.ps1");
const CLAUDE_HOOK_SH: &str = include_str!("shell_integration/claude_hook.sh");
/// Startup files for the `ZDOTDIR` zsh is started with, each sourcing the
/// user's own.
const ZSH_STARTUP_FILES: [(&str, &str); 3] = [
    (".zshenv", include_str!("shell_integration/zsh/zshenv.zsh")),
    (
        ".zprofile",
        include_str!("shell_integration/zsh/zprofile.zsh"),
    ),
    (".zshrc", include_str!("shell_integration/zsh/zshrc.zsh")),
];

const PI_SUBCOMMANDS_WITHOUT_SESSION: &[&str] = &[
    "install",
    "remove",
    "uninstall",
    "update",
    "list",
    "config",
    "plugin",
    "plugins",
    "help",
];

/// SOLO: The subcommands of the agents the integration scripts wrap that
/// don't run a session with the agent here (signing in, settings, updates,
/// background sessions): the scripts run them as typed, without Solo's
/// hooks, and Solo doesn't take them for an agent at work. The scripts list
/// the same ones; a test checks they agree.
pub const AGENT_SUBCOMMANDS_WITHOUT_SESSION: &[(&str, &[&str])] = &[
    (
        "claude",
        &[
            "agents",
            "auth",
            "auto-mode",
            "doctor",
            "gateway",
            "import",
            "install",
            "logs",
            "mcp",
            "plugin",
            "plugins",
            "purge",
            "respawn",
            "rm",
            "setup-token",
            "stop",
            "kill",
            "ultrareview",
            "update",
            "upgrade",
        ],
    ),
    (
        "codex",
        &[
            "login",
            "logout",
            "mcp",
            "mcp-server",
            "plugin",
            "completion",
            "update",
            "doctor",
            "sandbox",
            "debug",
            "apply",
            "app",
            "app-server",
            "remote-control",
            "exec-server",
            "cloud",
            "features",
            "help",
            "agents",
            "archive",
            "delete",
            "unarchive",
            "migrate-rollouts",
            "queue",
            // Its version (clap's short flag for it).
            "-V",
        ],
    ),
    (
        "copilot",
        &[
            "app",
            "login",
            "help",
            "init",
            "config",
            "update",
            "version",
            "sessions",
            "memories",
            "plugin",
            "mcp",
            "skill",
            "instruction",
            "lsp",
            "sandbox",
            "completion",
        ],
    ),
    ("pi", PI_SUBCOMMANDS_WITHOUT_SESSION),
    ("omp", PI_SUBCOMMANDS_WITHOUT_SESSION),
];

/// SOLO: Subcommands the scripts run as typed that still run a session with
/// the agent in the terminal: `claude attach` shows a background session.
#[cfg(test)]
const AGENT_SESSIONS_RUN_AS_TYPED: &[(&str, &[&str])] = &[("claude", &["attach"])];

/// SOLO: Arguments that only ask an agent for its version or its usage.
/// Not `-v`, which is aider's `--verbose`.
const AGENT_INFO_ARGUMENTS: &[&str] = &["--version", "--help", "-h"];

/// SOLO: Whether the agent `program` (its name, lowercased), run with
/// `first_argument`, only prints something or manages the agent, without
/// running a session with it (`codex login`, `claude --version`).
/// Subcommands match as typed: the agents take `claude Doctor` for a prompt.
pub fn agent_runs_without_session(program: &str, first_argument: &str) -> bool {
    AGENT_INFO_ARGUMENTS.contains(&first_argument)
        || AGENT_SUBCOMMANDS_WITHOUT_SESSION
            .iter()
            .any(|(agent, subcommands)| *agent == program && subcommands.contains(&first_argument))
}

/// The environment variable that gives an integrated shell its terminal's
/// nonce, which it adds to `OSC 633` sequences. Anything else the terminal
/// shows (`cat`ed files, web pages, remote output) can print those sequences
/// too, but can't know the nonce.
pub const SHELL_NONCE_ENV: &str = "SOLO_SHELL_NONCE";

/// SOLO: The environment variable with the key agent status reports carry
/// (`OSC 6973 ; agent ; nonce=<key>`). The integration scripts take the shell
/// nonce out of the environment so programs can't fake prompt marks, but the
/// hooks agents run must report, so they get this instead: derived one-way
/// from the nonce, so it can't be turned back into it, and computed again
/// from the nonce when Solo reconnects to the terminal.
pub const AGENT_TOKEN_ENV: &str = "SOLO_AGENT_TOKEN";

/// The agent report key of a terminal started with `nonce`.
pub fn agent_token(nonce: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::new()
        .chain_update(b"solo-agent-report\0")
        .chain_update(nonce.as_bytes())
        .finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The environment variable with the terminal's id, which `solo-cli agent`
/// names terminals by.
pub const TERMINAL_ID_ENV: &str = "SOLO_TERMINAL_ID";
/// SOLO: The environment variable with the folder the agent hook keeps the
/// files an agent is about to edit in, as they are (see
/// `solo_agent_hook`'s `record`).
pub const ORIGINALS_ENV: &str = "SOLO_AGENT_ORIGINALS";
/// The environment variable with the path of `solo-cli`, for agents to drive
/// Solo with (`solo-cli agent ...`).
pub const CLI_ENV: &str = "SOLO_CLI";
/// SOLO: the environment variable with the single-instance name of the Solo
/// the terminal is in, for `solo-cli` there to reach that Solo when its data
/// folder isn't the default one (see `release_channel::instance_identifier`).
pub const INSTANCE_ENV: &str = "SOLO_INSTANCE";

/// SOLO: Gives a local terminal its id and the path of `solo-cli`.
///
/// When Solo is packaged (the Microsoft Store), that's its copy in Solo's
/// data folder, which still works in the terminal after Solo is updated (see
/// [`crate::stable_programs`]). Its folder goes on the terminal's `PATH`, so
/// `solo-cli` can be typed there: neither the installer nor the zip puts
/// Solo's folder on the user's `PATH`.
pub fn add_terminal_env(env: &mut HashMap<String, String>) {
    let terminal_id = new_nonce()[..8].to_string();
    // SOLO: where the agent hook keeps the files an agent is about to edit
    // as they are, for the terminal's pending changes in folders too big to
    // snapshot.
    env.insert(
        ORIGINALS_ENV.to_string(),
        paths::data_dir()
            .join("agent_turns")
            .join("originals")
            .join(&terminal_id)
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(TERMINAL_ID_ENV.to_string(), terminal_id);
    #[cfg(windows)]
    env.insert(
        INSTANCE_ENV.to_string(),
        release_channel::instance_identifier(paths::instance_data_dir().map(|dir| dir.as_path())),
    );
    if let Some(cli) = crate::stable_programs::program_path("solo-cli") {
        if let Some(dir) = cli.parent() {
            add_cli_dir_to_path(env, dir, util::packaged::is_packaged());
        }
        env.insert(CLI_ENV.to_string(), cli.to_string_lossy().into_owned());
    }
}

/// SOLO: Puts the folder `solo-cli` is in on the terminal's `PATH`. A
/// packaged Solo's folder holds only Solo's own programs, so it goes first.
/// An installed Solo's folder also has `conpty.dll`, `OpenConsole.exe` and
/// the like, which mustn't win over the user's own: it goes last, and only
/// if it isn't on `PATH` already.
fn add_cli_dir_to_path(env: &mut HashMap<String, String>, dir: &Path, packaged: bool) {
    if packaged {
        prepend_to_path(env, dir);
    } else {
        append_to_path(env, dir);
    }
}

/// The key of `PATH` in `env` (whatever its case, as Windows spells it
/// `Path`), and its value there or, if `env` has none, Solo's own.
fn path_entry(env: &HashMap<String, String>) -> (String, String) {
    let key = env
        .keys()
        .find(|key| key.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string());
    let current = env
        .get(&key)
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    (key, current)
}

/// Puts `dir` first on the `PATH` in `env`, or on Solo's own `PATH` if `env`
/// has none.
fn prepend_to_path(env: &mut HashMap<String, String>, dir: &Path) {
    let (key, current) = path_entry(env);
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(std::env::split_paths(&current).filter(|path| !same_dir(path, dir)));
    if let Ok(joined) = std::env::join_paths(dirs) {
        env.insert(key, joined.to_string_lossy().into_owned());
    }
}

/// Puts `dir` last on the `PATH` in `env` (or Solo's own `PATH` if `env` has
/// none), unless it's on it already.
fn append_to_path(env: &mut HashMap<String, String>, dir: &Path) {
    let (key, current) = path_entry(env);
    if std::env::split_paths(&current).any(|path| same_dir(&path, dir)) {
        return;
    }
    // The rest of `PATH` stays as it is, empty entries and all.
    let separator = if cfg!(windows) { ';' } else { ':' };
    let Ok(dir) = std::env::join_paths([dir]) else {
        return;
    };
    let mut path = current;
    if !path.is_empty() && !path.ends_with(separator) {
        path.push(separator);
    }
    path.push_str(&dir.to_string_lossy());
    env.insert(key, path);
}

/// Whether two `PATH` entries name the same folder: on Windows whatever their
/// case and separators, and with or without a separator at the end.
fn same_dir(entry: &Path, dir: &Path) -> bool {
    let normalize = |path: &Path| {
        let text = path.to_string_lossy();
        let text = if cfg!(windows) {
            text.replace('/', "\\").to_lowercase()
        } else {
            text.into_owned()
        };
        text.trim_end_matches(std::path::MAIN_SEPARATOR).to_string()
    };
    normalize(entry) == normalize(dir)
}

/// The environment variable with the path of `solo-agent-hook`, which agents
/// and scripts run in Solo's terminals report their status with.
pub const AGENT_HOOK_ENV: &str = "SOLO_AGENT_HOOK";

/// Upper bound on remembered blocks; older ones have scrolled out of history anyway.
const MAX_BLOCKS: usize = 10_000;

/// Adds the integration script to an interactive shell that supports it.
///
/// Shells with user-provided arguments are left alone, since the script has to
/// own the command line to load itself after the user's profile.
///
/// `program` is what `shell` resolves to, which for [`Shell::System`] is the
/// system's default shell. zsh is integrated through its environment, `env`.
pub fn integrate_shell(
    shell: Shell,
    program: &str,
    is_windows: bool,
    env: &mut HashMap<String, String>,
) -> Shell {
    let program = match &shell {
        Shell::System => program,
        Shell::Program(program) => program.as_str(),
        Shell::WithArguments { .. } => return shell,
    };
    // Unused by shells that aren't integrated below.
    let nonce = new_nonce();
    env.insert(AGENT_TOKEN_ENV.to_string(), agent_token(&nonce));
    env.insert(SHELL_NONCE_ENV.to_string(), nonce);
    // How agents and scripts report their status (docs/agent-status-protocol.md).
    if let Some(hook) = agent_hook_executable() {
        env.insert(
            AGENT_HOOK_ENV.to_string(),
            hook.to_string_lossy().into_owned(),
        );
    }
    let stem = Path::new(program)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase());
    let args = match stem.as_deref() {
        Some("powershell" | "pwsh") => {
            match powershell_script_command("powershell-integration", POWERSHELL_SCRIPT) {
                Ok(command) => vec![
                    "-NoLogo".to_string(),
                    "-NoExit".to_string(),
                    "-Command".to_string(),
                    command,
                ],
                Err(error) => {
                    log::warn!("failed to write the PowerShell shell integration script: {error}");
                    return shell;
                }
            }
        }
        // The bash.exe in System32 runs WSL, which can't read the script's path.
        Some("bash") if !(is_windows && program.to_lowercase().contains("system32")) => {
            match write_script(
                &format!("bash-integration-{}.sh", contents_hash(&[BASH_SCRIPT])),
                BASH_SCRIPT,
            ) {
                Ok(path) => vec!["--rcfile".to_string(), path, "-i".to_string()],
                Err(error) => {
                    log::warn!("failed to write the bash shell integration script: {error}");
                    return shell;
                }
            }
        }
        Some("fish") => match write_script(
            &format!("fish-integration-{}.fish", contents_hash(&[FISH_SCRIPT])),
            FISH_SCRIPT,
        ) {
            Ok(path) => vec![
                "--init-command".to_string(),
                format!("source '{}'", path.replace('\'', "\\'")),
            ],
            Err(error) => {
                log::warn!("failed to write the fish shell integration script: {error}");
                return shell;
            }
        },
        // zsh has no option for an extra rc file; it's started with a ZDOTDIR
        // whose startup files load the user's and then the integration.
        Some("zsh") => {
            if let Err(error) = integrate_zsh(env) {
                log::warn!("failed to write the zsh shell integration scripts: {error}");
            }
            return shell;
        }
        _ => return shell,
    };
    Shell::WithArguments {
        program: program.to_string(),
        args,
        title_override: None,
    }
}

/// 64 unpredictable bits: the hasher's keys are random.
pub(crate) fn new_nonce() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.write_u128(elapsed.as_nanos());
    }
    format!("{:016x}", hasher.finish())
}

fn integrate_zsh(env: &mut HashMap<String, String>) -> std::io::Result<()> {
    let mut contents = vec![ZSH_SCRIPT];
    for (name, script) in ZSH_STARTUP_FILES {
        contents.extend([name, script]);
    }
    let dir = format!("zsh-{}", contents_hash(&contents));
    let integration = write_script(&format!("{dir}/integration.zsh"), ZSH_SCRIPT)?;
    for (name, script) in ZSH_STARTUP_FILES {
        write_script(&format!("{dir}/{name}"), script)?;
    }
    let user_zdotdir = env
        .get("ZDOTDIR")
        .cloned()
        .or_else(|| std::env::var("ZDOTDIR").ok());
    if let Some(user_zdotdir) = user_zdotdir {
        env.insert("SOLO_USER_ZDOTDIR".to_string(), user_zdotdir);
    }
    let zdotdir = Path::new(&integration).parent().unwrap_or(Path::new("."));
    env.insert(
        "ZDOTDIR".to_string(),
        zdotdir.to_string_lossy().into_owned(),
    );
    env.insert("SOLO_ZSH_INTEGRATION".to_string(), integration);
    Ok(())
}

/// SOLO: The name of the folder the scripts go in.
const SCRIPTS_DIR_NAME: &str = "solo-shell-integration";

/// Where the scripts go: a directory of this user's own.
/// SOLO: also for other files agents read, such as the settings of the agent
/// generating commands (R3 L-S1).
///
/// SOLO: on Windows that's in Solo's data folder (or, packaged, its
/// package's), not the temp dir: cleaners empty that, and agents started
/// after that ran without their hooks, so without status reports or the
/// files each turn changed. The data folder is in the user's profile, which
/// only they (and administrators) can open, like their temp dir.
pub fn scripts_dir() -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        // /tmp is shared between users, who mustn't be able to swap the
        // scripts this user's shells and agents run.
        // SAFETY: getuid has no preconditions and can't fail.
        let uid = unsafe { libc::getuid() };
        let dir = std::env::temp_dir().join(format!("solo-shell-integration-{uid}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = std::fs::symlink_metadata(&dir)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(std::io::Error::other(format!(
                "{} isn't a private directory of this user",
                dir.display()
            )));
        }
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        // A packaged Solo's writes to its data folder may be redirected to a
        // place the shells (outside the package) don't see.
        Ok(windows_scripts_dir(
            util::packaged::package_shared_dir(),
            windows_data_dir(),
        ))
    }
}

/// SOLO: The scripts' folder on Windows: in the package's shared folder when
/// Solo is packaged (the Microsoft Store), else in Solo's data folder.
#[cfg_attr(unix, allow(dead_code))]
fn windows_scripts_dir(package_dir: Option<PathBuf>, data_dir: PathBuf) -> PathBuf {
    package_dir.unwrap_or(data_dir).join(SCRIPTS_DIR_NAME)
}

/// SOLO: Solo's data folder, for the scripts; tests write theirs to the temp
/// dir instead of the user's Solo data.
#[cfg(not(unix))]
fn windows_data_dir() -> PathBuf {
    if cfg!(any(test, feature = "test-support")) {
        std::env::temp_dir().join("solo-test-data")
    } else {
        paths::data_dir().clone()
    }
}

/// SOLO: The temp dir's folder Solo 2.5.2 and earlier wrote the scripts to
/// (on Windows, unpackaged), while it's there: terminals those Solos started
/// can still be open, as their terminal hosts outlive an update, and their
/// shells and agents name files there. So the files are written there too
/// for as long as this Solo runs, and written again if they go missing; if
/// the folder is gone when Solo first writes a file, it isn't made again.
fn legacy_scripts_dir() -> Option<&'static Path> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        if cfg!(unix) || cfg!(any(test, feature = "test-support")) {
            return None;
        }
        let primary = scripts_dir().ok()?;
        legacy_dir_for(
            util::packaged::package_shared_dir().is_some(),
            &std::env::temp_dir(),
            &primary,
        )
    })
    .as_deref()
}

/// The old scripts folder in `temp_dir`, if Solo isn't packaged (a packaged
/// Solo never used it), it's there and it isn't `primary`.
fn legacy_dir_for(packaged: bool, temp_dir: &Path, primary: &Path) -> Option<PathBuf> {
    let dir = temp_dir.join(SCRIPTS_DIR_NAME);
    (!packaged && dir.is_dir() && dir != primary).then_some(dir)
}

/// SOLO: a short hash of `contents`, which names the files Solo writes for
/// shells and agents by what's in them: Solo versions or builds running side
/// by side don't swap each other's, and a hook never points at the program of
/// another, maybe deleted, Solo (R3 L-S5). FNV-1a, which doesn't change
/// between Rust versions like `DefaultHasher` may.
fn contents_hash(contents: &[&str]) -> String {
    let hash = contents
        .iter()
        .flat_map(|part| part.bytes().chain([0]))
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ byte as u64).wrapping_mul(0x100000001b3)
        });
    format!("{:08x}", hash as u32)
}

/// Shells only load extra scripts from disk, so they go to [`scripts_dir`].
/// SOLO: Solo remembers each file it wrote, to write it again if it goes
/// missing while terminals that name it are open (see
/// [`restore_missing_files`]).
pub(crate) fn write_script(name: &str, script: &str) -> std::io::Result<String> {
    let path = scripts_dir()?.join(name);
    write_file(&path, script)?;
    let contents: std::sync::Arc<str> = script.into();
    remember_written(&path, &contents);
    if let Some(legacy) = legacy_scripts_dir() {
        let copy = legacy.join(name);
        match write_file(&copy, script) {
            Ok(()) => remember_written(&copy, &contents),
            Err(error) => log::debug!("failed to write {}: {error}", copy.display()),
        }
    }
    // Forward slashes work both natively and in Git Bash on Windows.
    Ok(path.to_string_lossy().replace('\\', "/"))
}

/// Writes `contents` to `path` unless it has them already.
fn write_file(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::read_to_string(path).ok().as_deref() != Some(contents) {
        // Written aside and renamed, so a shell starting meanwhile (in this
        // Solo or another) never reads half a script.
        let partial = path.with_extension(format!("{}.partial", std::process::id()));
        std::fs::write(&partial, contents)?;
        if let Err(error) = std::fs::rename(&partial, path) {
            std::fs::remove_file(&partial).ok();
            // Another Solo may have just written the same script.
            if std::fs::read_to_string(path).ok().as_deref() != Some(contents) {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// SOLO: The files Solo wrote for shells and agents in this run, with their
/// contents. A handful: their names are their contents' hashes.
static WRITTEN: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<PathBuf, std::sync::Arc<str>>>,
> = std::sync::LazyLock::new(Default::default);

fn remember_written(path: &Path, contents: &std::sync::Arc<str>) {
    WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(path.to_path_buf(), contents.clone());
}

/// SOLO: The kind of report an integrated shell sends (`OSC 6973 ; agent ;
/// nonce=<nonce> ; restore-files`) when a file its agent wrapper passes to an
/// agent is gone: Solo writes its files again ([`restore_missing_files`]) and
/// the wrapper waits a moment for them.
pub const RESTORE_FILES_REQUEST: &str = "restore-files";

/// SOLO: The kind of report an integrated shell sends (`OSC 6973 ; agent ;
/// nonce=<nonce> ; no-hooks ; <agent>`) when it starts an agent without
/// Solo's hooks, as their files couldn't be written again.
pub const NO_HOOKS_REPORT: &str = "no-hooks";

/// SOLO: The kind of report an integrated shell's Codex wrapper sends
/// (`OSC 6973 ; agent ; nonce=<nonce> ; hooked ; codex`) when it starts Codex
/// with Solo's hooks: Codex runs its SessionStart hook with its first turn,
/// so until a prompt is sent its hooks report nothing, and Solo knows from
/// this that there's no conversation to continue yet. Without it, as for a
/// terminal started before Codex's hooks were turned on, a codex of the
/// user's own or one typed by its path, Solo continues Codex's most recent
/// session (G88).
pub const HOOKED_REPORT: &str = "hooked";

/// SOLO: Writes again the files Solo wrote for shells and agents that have
/// gone missing (a temp or disk cleaner, by hand): the agent wrappers of
/// terminals already open keep naming them, and without them agents run
/// without status reports. Called when a command starts in an integrated
/// terminal (cheap: a check that each file is there) and when a wrapper
/// finds a file missing ([`RESTORE_FILES_REQUEST`]).
///
/// With `regenerate` (and the first time in a run), it first writes the
/// agents' files a new terminal gets, which also covers terminals an earlier
/// run of Solo started (they outlive a restart in their terminal hosts).
/// Returns how many missing files it wrote again.
pub fn restore_missing_files(regenerate: bool) -> usize {
    static REGENERATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !REGENERATED.swap(true, std::sync::atomic::Ordering::Relaxed) || regenerate {
        write_agent_files();
    }
    let missing: Vec<(PathBuf, std::sync::Arc<str>)> = WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|(path, _)| !path.exists())
        .map(|(path, contents)| (path.clone(), contents.clone()))
        .collect();
    let mut restored = 0;
    for (path, contents) in missing {
        match write_file(&path, &contents) {
            Ok(()) => {
                log::info!("wrote {} again: it had gone missing", path.display());
                restored += 1;
            }
            Err(error) => log::warn!("failed to write {} again: {error}", path.display()),
        }
    }
    restored
}

/// SOLO: Writes the files agents in a new terminal get, as
/// `project::terminals` does for each terminal.
fn write_agent_files() {
    let is_windows = cfg!(windows);
    let mut env = HashMap::default();
    integrate_claude_code(is_windows, false, &mut env);
    integrate_copilot(is_windows, &mut env);
    integrate_opencode(&mut env);
    crate::agent_integrations::integrate_more_agents(is_windows, &mut env);
}

/// A `-Command` for PowerShell that runs `script`, which is written to the
/// temp dir as `<name>-<hash>.ps1` (by its contents, so Solo versions running
/// side by side don't swap each other's scripts).
///
/// The script runs as a script block read from the file rather than with
/// `-File` or `. '<path>'`: those fail under the `Restricted` execution policy,
/// Windows PowerShell's default. It replaces `-EncodedCommand`, whose base64
/// command lines security software tends to stop.
pub fn powershell_script_command(name: &str, script: &str) -> std::io::Result<String> {
    // FNV-1a, which doesn't change between Rust versions like `DefaultHasher` may.
    let hash = script.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x100000001b3)
    });
    let path = write_script(&format!("{name}-{:08x}.ps1", hash as u32), script)?;
    Ok(powershell_load_command(&path))
}

fn powershell_load_command(path: &str) -> String {
    format!(
        ". ([scriptblock]::Create([IO.File]::ReadAllText('{}', [Text.Encoding]::UTF8)))",
        powershell_single_quoted(path)
    )
}

/// SOLO: `text` for inside a PowerShell single-quoted string: each single
/// quote doubled, curly ones included, which PowerShell takes for single
/// quotes too (R3 L-S2).
pub fn powershell_single_quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted
}

/// SOLO: What the `claude_code_cite_paths` setting asks Claude Code. ASCII
/// without `% & ^ " < > | !`: an npm-installed `claude.cmd` runs through
/// cmd.exe, which rewrites them in the arguments it passes on.
pub const CLAUDE_CITE_PATHS_PROMPT: &str = "When you cite code in a reply, write every location as path:line, such as src/main.rs:42, with the path relative to the working directory. Never write a bare :line. When you cite several lines of one file, repeat the path for each line.";

/// SOLO: Lets Claude Code started from the integrated shell report what it's
/// doing through hooks, which is more reliable than reading it from the output.
///
/// The hooks go in a settings file whose path the shell scripts get in
/// `SOLO_CLAUDE_SETTINGS`; they wrap `claude` to pass it with `--settings`,
/// which adds to the user's own settings and hooks without changing them.
/// Each hook writes an [`AgentHook`] to the terminal.
///
/// With `cite_paths` (the `claude_code_cite_paths` setting) the wrappers also
/// pass [`CLAUDE_CITE_PATHS_PROMPT`] with `--append-system-prompt`, given in
/// `SOLO_CLAUDE_APPEND_PROMPT`.
pub fn integrate_claude_code(
    is_windows: bool,
    cite_paths: bool,
    env: &mut HashMap<String, String>,
) {
    clear_claude_cite_paths(env);
    match write_claude_code_settings(is_windows) {
        Ok(path) => {
            env.insert("SOLO_CLAUDE_SETTINGS".to_string(), path);
            if cite_paths {
                env.insert(
                    "SOLO_CLAUDE_APPEND_PROMPT".to_string(),
                    CLAUDE_CITE_PATHS_PROMPT.to_string(),
                );
            }
        }
        Err(error) => log::warn!("failed to write the Claude Code hook settings: {error}"),
    }
}

/// SOLO: Removes the citation request from a new terminal's environment.
/// `SOLO_*` variables of the Solo process are kept in new terminals, so a Solo
/// started from a Solo terminal would otherwise pass on its parent's request
/// when the setting is off here.
pub fn clear_claude_cite_paths(env: &mut HashMap<String, String>) {
    env.remove("SOLO_CLAUDE_APPEND_PROMPT");
}

/// SOLO: the remote debugging port of Solo's browser, when it's open (the
/// `browser.allow_agent_control` setting, "Open Debugging Port"). 0 when it's not.
static BROWSER_DEBUGGING_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// SOLO: Sets the port terminals started from now on hand to tools, or `None`
/// to hand them nothing.
pub fn set_browser_debugging_port(port: Option<u16>) {
    BROWSER_DEBUGGING_PORT.store(port.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
}

pub fn browser_debugging_port() -> Option<u16> {
    match BROWSER_DEBUGGING_PORT.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        port => Some(port),
    }
}

/// SOLO: Gives terminals the browser's debugging endpoint in
/// `SOLO_BROWSER_CDP`, for tools that don't speak MCP, when the port is open.
/// Claude Code and Codex don't need it: they get Solo's browser tools with the
/// IDE tools (`ide_tools`), with no Node.js.
pub fn integrate_browser(_is_windows: bool, env: &mut HashMap<String, String>) {
    let Some(port) = browser_debugging_port() else {
        return;
    };
    env.insert(
        "SOLO_BROWSER_CDP".to_string(),
        format!("http://127.0.0.1:{port}"),
    );
}

/// SOLO: Lets Codex started from the integrated shell report what it's doing
/// through hooks, so its turns are tracked like Claude Code's.
///
/// The shell scripts wrap `codex` to pass the hooks as `-c hooks.<event>=...`
/// config overrides, one per line in `SOLO_CODEX_ARGS`: Codex adds them to
/// the user's own config and hooks for that session, without changing
/// `config.toml`. Codex runs hooks it doesn't trust yet only after asking, so
/// the first session shows its hook review once.
///
/// The hooks run `solo-agent-hook`, which reads the event from Codex's input
/// (the same events as Claude Code's). Codex runs a hook command with the
/// session's shell: `sh -c` elsewhere, but on Windows (since Codex 0.114)
/// `powershell.exe -NoProfile -Command`, or `cmd /C` only if it finds no
/// PowerShell. So on Windows the command names the program by its full path
/// rather than through an environment variable: PowerShell doesn't expand
/// `%VAR%`, and looking up the unknown command made it fail after seconds.
///
/// With `report_edits` (the `codex_edit_hooks` setting), a `PostToolUse` hook
/// for Codex's `apply_patch` reports the files each patch edits, so a turn is
/// only those (R3 M5). It's off by default: Codex waits for each hook, and on
/// Windows starting PowerShell for it adds about a second to every patch.
pub fn integrate_codex(is_windows: bool, report_edits: bool, env: &mut HashMap<String, String>) {
    let Some(hook) = agent_hook_executable() else {
        return;
    };
    let hook = if is_windows {
        path_for_any_windows_shell(&hook)
    } else {
        hook.to_string_lossy().into_owned()
    };
    match codex_hook_args(is_windows, &hook, report_edits) {
        Some(mut args) => {
            // SOLO: and its log events, for how fast its model answers and
            // which files its patches edit.
            if !codex_has_own_telemetry(env)
                && let Some(receiver) = agent_sessions::codex_otel::receiver()
            {
                args.extend(receiver.codex_config_overrides());
                // SOLO: the receiver is on 127.0.0.1, which Codex would
                // send through the system proxy.
                crate::ide_tools::bypass_proxy_for_loopback(env);
                shorten_codex_log_batches(env, |name| std::env::var(name).ok());
            }
            env.insert("SOLO_CODEX_ARGS".to_string(), args.join("\n"));
        }
        None => {
            log::warn!("Codex can't be given a hook command for {hook}: it won't report its status")
        }
    }
}

/// SOLO: How often Codex sends its log events, in ms, unless the user chose:
/// its OpenTelemetry SDK batches them for 1 s by default
/// (`OTEL_BLRP_SCHEDULE_DELAY`), which a turn's end waits for, to know which
/// files the turn's patches edited.
const CODEX_LOG_BATCH_MS: &str = "200";

/// SOLO: Makes Codex send its log events every [`CODEX_LOG_BATCH_MS`],
/// unless the terminal or Solo has `OTEL_BLRP_SCHEDULE_DELAY` already. It's
/// the OpenTelemetry SDKs' variable, so other programs in the terminal that
/// send log events batch them as often.
fn shorten_codex_log_batches(
    env: &mut HashMap<String, String>,
    process_env: impl Fn(&str) -> Option<String>,
) {
    const NAME: &str = "OTEL_BLRP_SCHEDULE_DELAY";
    if env.contains_key(NAME) || process_env(NAME).is_some() {
        return;
    }
    env.insert(NAME.to_string(), CODEX_LOG_BATCH_MS.to_string());
}

/// SOLO: Whether the user (or an administrator) set up Codex's telemetry
/// themselves: Solo's `-c otel.exporter=...` would replace theirs, so it's
/// left out. Codex reads it from its config, managed config and
/// requirements files.
fn codex_has_own_telemetry(env: &HashMap<String, String>) -> bool {
    agent_sessions::codex_otel::user_configures_telemetry(&codex_config_files(env))
}

/// SOLO: Gives Codex `instructions` (what [`crate::ide_tools::agent_cli_instructions`]
/// says) as its `developer_instructions`, through the codex wrapper's
/// `SOLO_CODEX_ARGS`.
///
/// Codex hands an MCP server's instructions to its model only as the
/// description of the server's tools: with a model that searches for tools,
/// only the first 250 characters show up front, and the IDE tools' own
/// instructions come before them. So Codex is told directly too.
///
/// A `-c developer_instructions=...` replaces the user's own, so it's left
/// out when their config, an administrator's, or a project's `.codex` has
/// `developer_instructions` as a top-level key, or can't be read as TOML.
///
/// Projects are looked up from `working_directory`, the folder the terminal
/// starts in, up to the home folder or the drive's root: a Codex started
/// after a `cd` into another project there doesn't have that project's
/// config looked at.
pub fn integrate_codex_agent_cli(
    instructions: &str,
    working_directory: Option<&Path>,
    env: &mut HashMap<String, String>,
) {
    let mut files = codex_config_files(env);
    if let Some(directory) = working_directory {
        // The home folder's `.codex` is the user's own, read above (or not,
        // if `CODEX_HOME` is elsewhere).
        let home = util::paths::home_dir();
        files.extend(
            directory
                .ancestors()
                .take_while(|dir| !same_dir(dir, home))
                .map(|dir| dir.join(".codex").join("config.toml")),
        );
    }
    if files
        .iter()
        .any(|path| codex_config_has_developer_instructions(path))
    {
        return;
    }
    let Some(argument) = codex_developer_instructions_override(instructions) else {
        log::warn!("Codex can't be given the solo-cli instructions as a TOML literal string");
        return;
    };
    let args = env.entry("SOLO_CODEX_ARGS".to_string()).or_default();
    if !args.is_empty() {
        args.push('\n');
    }
    args.push_str("-c\n");
    args.push_str(&argument);
}

/// Whether the Codex config file at `path` has `developer_instructions` as a
/// top-level key. A file that's there but can't be read or parsed counts as
/// having it: Solo's override would replace whatever Codex makes of it.
fn codex_config_has_developer_instructions(path: &Path) -> bool {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            log::warn!("failed to read {}: {error}", path.display());
            return true;
        }
    };
    match toml::from_str::<toml::Table>(&contents) {
        Ok(table) => table.contains_key("developer_instructions"),
        Err(error) => {
            log::warn!("{} isn't TOML Solo can read: {error}", path.display());
            true
        }
    }
}

/// The `-c` value that sets Codex's `developer_instructions` to
/// `instructions`, as a TOML literal string (see [`codex_hook_args`] for
/// why); `None` if one can't hold it.
fn codex_developer_instructions_override(instructions: &str) -> Option<String> {
    (!instructions.is_empty() && !instructions.contains(['\'', '\n', '\r']))
        .then(|| format!("developer_instructions='{instructions}'"))
}

/// The config files Codex reads its settings from: the user's, and an
/// administrator's managed config and requirements.
fn codex_config_files(env: &HashMap<String, String>) -> Vec<PathBuf> {
    let var = |name: &str| {
        env.get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
            .filter(|value| !value.is_empty())
    };
    let home = var("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::paths::home_dir().join(".codex"));
    let mut files = vec![
        home.join("config.toml"),
        home.join("managed_config.toml"),
        home.join("requirements.toml"),
    ];
    if cfg!(windows) {
        if let Some(program_data) = var("ProgramData") {
            let dir = Path::new(&program_data).join("OpenAI").join("Codex");
            files.push(dir.join("requirements.toml"));
            files.push(dir.join("managed_config.toml"));
        }
    } else {
        files.push(PathBuf::from("/etc/codex/requirements.toml"));
        files.push(PathBuf::from("/etc/codex/managed_config.toml"));
    }
    files
}

/// SOLO: Lets GitHub Copilot CLI started from the integrated shell report
/// what it's doing through hooks, so its turns are tracked like Claude Code's.
///
/// The hooks are in a plugin Solo writes (`copilot-plugin-<hash>` beside the
/// shell scripts), whose folder the shell scripts get in `SOLO_COPILOT_PLUGIN`;
/// they wrap `copilot` to load it with `--plugin-dir`, for that session only.
/// Nothing is installed into Copilot's own folder.
///
/// Each hook runs `solo-agent-hook` with the kind of report as its argument,
/// so it works whether or not Copilot passes the event on stdin; Copilot runs
/// hooks with PowerShell on Windows and bash elsewhere.
pub fn integrate_copilot(is_windows: bool, env: &mut HashMap<String, String>) {
    let Some(hook) = agent_hook_executable() else {
        return;
    };
    match write_copilot_plugin(&hook.to_string_lossy(), is_windows) {
        Ok(dir) => {
            env.insert("SOLO_COPILOT_PLUGIN".to_string(), dir);
        }
        Err(error) => log::warn!("failed to write the Copilot hook plugin: {error}"),
    }
    // SOLO: and its telemetry to a file of this terminal's, for how fast its
    // model answers, unless the user set up telemetry of their own.
    if !copilot_has_own_telemetry(env)
        && let Some(path) = env
            .get(TERMINAL_ID_ENV)
            .and_then(|terminal_id| copilot_telemetry_file(terminal_id))
    {
        remove_old_copilot_telemetry(&path);
        env.insert(
            COPILOT_TELEMETRY_FILE_ENV.to_string(),
            path.to_string_lossy().into_owned(),
        );
    }
}

/// SOLO: Makes Copilot CLI write its OpenTelemetry signals to this file, as
/// JSON lines (and turns its telemetry on). Prompts and answers aren't in
/// them unless the user asks for that.
const COPILOT_TELEMETRY_FILE_ENV: &str = "COPILOT_OTEL_FILE_EXPORTER_PATH";
/// Telemetry files of terminals older than this are deleted.
const COPILOT_TELEMETRY_KEPT_FOR: std::time::Duration =
    std::time::Duration::from_secs(3 * 24 * 60 * 60);

/// SOLO: The file the Copilot CLI sessions of the terminal with id
/// `terminal_id` write their telemetry to.
pub fn copilot_telemetry_file(terminal_id: &str) -> Option<PathBuf> {
    let valid = !terminal_id.is_empty()
        && terminal_id.len() <= 64
        && terminal_id.chars().all(|c| c.is_ascii_alphanumeric());
    valid.then(|| scripts_dir().ok()).flatten().map(|dir| {
        dir.join("copilot-otel")
            .join(format!("{terminal_id}.jsonl"))
    })
}

/// Whether the user set up Copilot's telemetry themselves.
fn copilot_has_own_telemetry(env: &HashMap<String, String>) -> bool {
    let own = |name: &str| {
        name.starts_with("COPILOT_OTEL_")
            || name == "OTEL_EXPORTER_OTLP_ENDPOINT"
            || name == "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"
    };
    env.keys().any(|name| own(name))
        || std::env::vars_os().any(|(name, _)| own(&name.to_string_lossy()))
}

/// Deletes other terminals' telemetry files that are a few days old, and
/// makes the folder for this one's.
fn remove_old_copilot_telemetry(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    if let Err(error) = std::fs::create_dir_all(dir) {
        log::warn!("failed to make the Copilot telemetry folder: {error}");
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > COPILOT_TELEMETRY_KEPT_FOR);
        if old {
            std::fs::remove_file(entry.path()).ok();
        }
    }
}

fn write_copilot_plugin(hook: &str, is_windows: bool) -> std::io::Result<String> {
    let manifest = serde_json::json!({
        "name": "solo",
        "version": "1.0.0",
        "description": "Reports what Copilot is doing to the Solo terminal it runs in.",
    });
    let manifest = serde_json::to_string_pretty(&manifest).map_err(std::io::Error::other)?;
    let hooks =
        serde_json::to_string_pretty(&copilot_hooks(hook)).map_err(std::io::Error::other)?;
    let dir = format!("copilot-plugin-{}", contents_hash(&[&manifest, &hooks]));
    write_script(&format!("{dir}/.claude-plugin/plugin.json"), &manifest)?;
    let hooks_path = write_script(&format!("{dir}/hooks/hooks.json"), &hooks)?;
    let dir = Path::new(&hooks_path)
        .parent()
        .and_then(Path::parent)
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(if is_windows {
        dir.replace('/', "\\")
    } else {
        dir
    })
}

/// Copilot hooks in Claude Code's format (PascalCase events), for each event
/// Solo reports, with the kind of report each one is.
fn copilot_hooks(hook: &str) -> serde_json::Value {
    let powershell_path = powershell_single_quoted(hook);
    let sh_path = hook.replace('\'', r"'\''");
    let group = |kind: AgentHookKind| {
        let kind = kind.as_str();
        serde_json::json!([{
            "hooks": [{
                "type": "command",
                "powershell": format!("& '{powershell_path}' {kind} --agent copilot"),
                "bash": format!("'{sh_path}' {kind} --agent copilot"),
                "timeout": 5,
            }]
        }])
    };
    serde_json::json!({
        "hooks": {
            "SessionStart": group(AgentHookKind::SessionStarted),
            "UserPromptSubmit": group(AgentHookKind::PromptSubmitted),
            "PermissionRequest": group(AgentHookKind::NeedsInput),
            "Stop": group(AgentHookKind::Stopped),
        }
    })
}

/// SOLO: Lets OpenCode started from the integrated shell report what it's
/// doing, so its turns are tracked like Claude Code's.
///
/// OpenCode has no command hooks, only JavaScript plugins, so Solo writes
/// plugins (beside the shell scripts) that run `solo-agent-hook report` on
/// OpenCode's events. The shell scripts wrap `opencode` to load them for that
/// session only, unless the user set the variable themselves; nothing is
/// written to OpenCode's own config:
/// - OpenCode 2 runs a shared server for all its clients, so the plugin is a
///   TUI plugin (it runs in the terminal) listed in
///   `OPENCODE_CLI_CONFIG_CONTENT`, from `SOLO_OPENCODE_CLI_CONFIG`
///   (<https://opencode.ai/docs/cli/config/#inline-config>). That list
///   replaces the one in the user's `cli.json`, so it's theirs plus Solo's.
/// - OpenCode 1 loads plugins from the extra config folder in
///   `OPENCODE_CONFIG_DIR`, from `SOLO_OPENCODE_CONFIG_DIR`
///   (<https://docs.opencode.ai/docs/config/#custom-directory>).
pub fn integrate_opencode(env: &mut HashMap<String, String>) {
    if agent_hook_executable().is_none() {
        return;
    }
    let (plugin, config_dir) = match write_opencode_plugins() {
        Ok(paths) => paths,
        Err(error) => {
            log::warn!("failed to write the OpenCode plugins: {error}");
            return;
        }
    };
    env.insert("SOLO_OPENCODE_CONFIG_DIR".to_string(), config_dir);
    let path = opencode_cli_config_path(env);
    let user_settings = std::fs::read_to_string(&path).ok();
    let user_settings = user_settings
        .as_deref()
        .map(|contents| (contents, path.parent().unwrap_or(Path::new("/"))));
    match opencode_cli_config(&plugin, user_settings) {
        Some(config) => {
            env.insert("SOLO_OPENCODE_CLI_CONFIG".to_string(), config);
        }
        None => log::warn!(
            "{} isn't JSON Solo can read: OpenCode 2 won't report its status",
            path.display()
        ),
    }
}

const OPENCODE_SHARED: &str = include_str!("shell_integration/opencode/solo-opencode.js");
const OPENCODE_TUI_PLUGIN: &str = include_str!("shell_integration/opencode/tui.js");
const OPENCODE_V1_PLUGIN: &str = include_str!("shell_integration/opencode/solo-v1.js");

/// Writes the OpenCode 2 plugin folder and OpenCode 1's config folder (whose
/// plugin imports from the former); returns the plugin's file URL and the
/// config folder.
fn write_opencode_plugins() -> std::io::Result<(String, String)> {
    let dir = format!(
        "opencode-{}",
        contents_hash(&[OPENCODE_SHARED, OPENCODE_TUI_PLUGIN, OPENCODE_V1_PLUGIN])
    );
    write_script(
        &format!("{dir}/opencode-plugin/solo-opencode.js"),
        OPENCODE_SHARED,
    )?;
    let tui = write_script(
        &format!("{dir}/opencode-plugin/tui.js"),
        OPENCODE_TUI_PLUGIN,
    )?;
    let v1 = write_script(
        &format!("{dir}/opencode-config/plugins/solo.js"),
        OPENCODE_V1_PLUGIN,
    )?;
    let plugin_dir = native_path(Path::new(&tui).parent().unwrap_or(Path::new("")));
    let plugin = url::Url::from_file_path(&plugin_dir).map_err(|()| {
        std::io::Error::other(format!("{} isn't an absolute path", plugin_dir.display()))
    })?;
    let config_dir = native_path(
        Path::new(&v1)
            .parent()
            .and_then(Path::parent)
            .unwrap_or(Path::new("")),
    );
    Ok((
        plugin.to_string(),
        config_dir.to_string_lossy().into_owned(),
    ))
}

/// `path` with the platform's separators (the scripts' paths use `/`).
pub(crate) fn native_path(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

/// Where OpenCode 2 keeps the user's CLI settings
/// (<https://opencode.ai/docs/cli/config/#configuration-file>).
fn opencode_cli_config_path(env: &HashMap<String, String>) -> PathBuf {
    env.get("XDG_CONFIG_HOME")
        .cloned()
        .or_else(|| std::env::var("XDG_CONFIG_HOME").ok())
        .filter(|dir| !dir.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".config"))
        .join("opencode")
        .join("cli.json")
}

/// OpenCode 2 CLI settings that load the plugin at `plugin` (a file URL) as
/// well as the user's own plugins, from their `cli.json` (its contents and
/// folder) if they have one, since an inline `plugins` list replaces theirs.
/// `None` if their `cli.json` can't be read as JSON: their plugins would be
/// lost.
fn opencode_cli_config(plugin: &str, user: Option<(&str, &Path)>) -> Option<String> {
    let mut plugins = Vec::new();
    if let Some((contents, dir)) = user.filter(|(contents, _)| !contents.trim().is_empty()) {
        let settings: serde_json::Value = serde_json::from_str(contents).ok()?;
        let user_plugins = settings
            .get("plugins")
            .and_then(|plugins| plugins.as_array())
            .cloned()
            .unwrap_or_default();
        // Relative paths are relative to cli.json's folder.
        let absolute = |package: &str| -> serde_json::Value {
            if ["./", "../", ".\\", "..\\"]
                .iter()
                .any(|prefix| package.starts_with(prefix))
            {
                dir.join(package).to_string_lossy().into_owned().into()
            } else {
                package.into()
            }
        };
        for entry in user_plugins {
            plugins.push(match entry {
                serde_json::Value::String(package) => absolute(&package),
                serde_json::Value::Object(mut entry) => {
                    let package = entry.get("package").and_then(|package| package.as_str());
                    if let Some(package) = package.map(absolute) {
                        entry.insert("package".to_string(), package);
                    }
                    serde_json::Value::Object(entry)
                }
                other => other,
            });
        }
    }
    plugins.push(serde_json::json!({ "package": plugin }));
    Some(serde_json::json!({ "plugins": plugins }).to_string())
}

/// The Codex events Solo reports, as in its `hooks` config.
const CODEX_HOOK_EVENTS: [&str; 5] = [
    "SessionStart",
    "UserPromptSubmit",
    "PermissionRequest",
    "Stop",
    // Pressing Esc ends the turn without a Stop.
    "Interrupt",
];

/// The `-c` arguments that add Solo's hooks, running the hook program at
/// `hook`, to a Codex session; `None` if there's no command for that path.
/// The values are TOML with literal (single-quoted) strings only: Codex reads
/// a value that isn't valid TOML as a plain string, silently, and Windows
/// PowerShell can't pass double quotes on to Codex.
///
/// Codex trusts a hook by a hash of its command and timeout, so changing
/// either (or Solo's folder, on Windows) makes it ask to trust them again.
///
/// With `report_edits`, also a `PostToolUse` hook for `apply_patch` only (its
/// matcher), Codex's tool for editing files, whose input is the patch. Codex
/// runs it for no other tool, such as its shell, and waits for it.
fn codex_hook_args(is_windows: bool, hook: &str, report_edits: bool) -> Option<Vec<String>> {
    let command = if is_windows {
        // SOLO: a short (8.3) path has a '~', which both shells take as it is.
        if is_bare_windows_path(hook) {
            format!("'{hook} --agent codex'")
        } else {
            codex_windows_hook_command(hook)?
        }
    } else {
        "'\"$SOLO_AGENT_HOOK\" --agent codex'".to_string()
    };
    let mut args: Vec<String> = CODEX_HOOK_EVENTS
        .iter()
        .flat_map(|event| {
            // Codex allows Interrupt hooks 3 seconds at most. The hook
            // takes a few milliseconds, but on Windows it's started by
            // PowerShell, which can take a second or more to start.
            let timeout = if *event == "Interrupt" { 3 } else { 10 };
            [
                "-c".to_string(),
                format!(
                    "hooks.{event}=[{{hooks=[{{type='command',command={command},timeout={timeout}}}]}}]"
                ),
            ]
        })
        .collect();
    if report_edits {
        args.push("-c".to_string());
        args.push(format!(
            "hooks.PostToolUse=[{{matcher='{CODEX_EDIT_TOOL}',hooks=[{{type='command',command={command},timeout=10}}]}}]"
        ));
    }
    Some(args)
}

/// SOLO: Codex's tool that edits files, as `tool_name` in its hooks' input
/// (`tool_input.command` is the patch, with paths relative to `cwd`).
const CODEX_EDIT_TOOL: &str = "apply_patch";

/// SOLO: `path` in a form both PowerShell and `cmd /C` run bare: as it is if
/// it needs no quoting, else its short (8.3) form if that doesn't either, which
/// Codex's `cmd /C` (without PowerShell) can run too (R3 L-S4).
fn path_for_any_windows_shell(path: &Path) -> String {
    let long = path.to_string_lossy().into_owned();
    if is_bare_windows_path(&long) {
        return long;
    }
    #[cfg(windows)]
    if let Some(short) = short_windows_path(path).filter(|short| is_bare_windows_path(short)) {
        return short;
    }
    long
}

/// Whether `path` runs as it is in both PowerShell and `cmd /C`.
fn is_bare_windows_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '\\' | ':' | '.' | '_' | '-' | '~'))
}

/// The short (8.3) form of `path`, if the volume has one.
#[cfg(windows)]
fn short_windows_path(path: &Path) -> Option<String> {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let long = windows::core::PCWSTR(wide.as_ptr());
    // SAFETY: `long` is a NUL-terminated string that outlives the calls, and
    // the buffer is as long as the length passed.
    let length = unsafe { GetShortPathNameW(long, None) } as usize;
    if length == 0 {
        return None;
    }
    let mut buffer = vec![0u16; length];
    let written = unsafe { GetShortPathNameW(long, Some(&mut buffer)) } as usize;
    if written == 0 || written >= length {
        return None;
    }
    buffer.truncate(written);
    std::ffi::OsString::from_wide(&buffer).into_string().ok()
}

/// The hook command for Codex on Windows, as a TOML literal string: one that
/// both PowerShell and `cmd /C` run (a bare path) if the path needs no
/// quoting, otherwise PowerShell's call of a quoted path, in a TOML multi-line
/// literal string since it has single quotes. `None` if TOML can't hold it.
fn codex_windows_hook_command(hook: &str) -> Option<String> {
    let plain = hook
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '\\' | ':' | '.' | '_' | '-'));
    if plain && !hook.is_empty() {
        return Some(format!("'{hook} --agent codex'"));
    }
    let quoted = powershell_single_quoted(hook);
    let command = format!("& '{quoted}' --agent codex");
    (!command.contains("'''") && !command.contains(['\n', '\r']))
        .then(|| format!("'''{command}'''"))
}

fn write_claude_code_settings(is_windows: bool) -> std::io::Result<String> {
    let hook = match agent_hook_executable() {
        Some(executable) => ClaudeHook::Executable(executable.to_string_lossy().into_owned()),
        None if is_windows => {
            ClaudeHook::PowerShell(write_script("claude-hook.ps1", CLAUDE_HOOK_POWERSHELL)?)
        }
        None => ClaudeHook::Sh(write_script("claude-hook.sh", CLAUDE_HOOK_SH)?),
    };
    let settings = claude_code_settings(&hook);
    let settings = serde_json::to_string_pretty(&settings).map_err(std::io::Error::other)?;
    write_script(&claude_code_settings_file_name(&settings), &settings)
}

/// The settings file's name, after its contents: Solos installed in
/// different places (or different versions of a packaged one) write different
/// hook paths, and a Claude Code already running in one of their terminals
/// keeps reading its own file.
fn claude_code_settings_file_name(settings: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(settings.as_bytes());
    let short: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("claude-settings-{short}.json")
}

/// Solo's hook program (the `solo_agent_hook` crate), shipped next to Solo.
///
/// When Solo is packaged, its copy in Solo's data folder: agents keep the
/// hook commands they're given for as long as they run, and their settings
/// file and Codex's trust are keyed by the path, which mustn't change with
/// each update (see [`crate::stable_programs`]).
pub(crate) fn agent_hook_executable() -> Option<PathBuf> {
    crate::stable_programs::program_path("solo-agent-hook")
}

/// What Claude Code runs for a hook.
#[derive(Clone, Debug, PartialEq)]
enum ClaudeHook {
    /// Solo's hook program, which starts in a few milliseconds.
    Executable(String),
    /// The scripts, when the program is missing. PowerShell takes most of a
    /// second to start.
    PowerShell(String),
    Sh(String),
}

/// Claude Code settings with a hook for each event that changes what it's doing.
fn claude_code_settings(hook: &ClaudeHook) -> serde_json::Value {
    let command = |kind: AgentHookKind| {
        // Exec form, so there's no shell in between. In the background, so
        // Claude Code doesn't wait for them.
        // SOLO: the hooks' `args` (exec form) need Claude Code 2.1.139 or
        // later, per its changelog ("Added hook `args: string[]` field (exec
        // form) that spawns the command directly without a shell"); `async`
        // is older (R3 L-S3). An older Claude Code would run `command`
        // through a shell, without the arguments.
        let (program, args) = match hook {
            // It reads the event from its input; the kind is a fallback.
            ClaudeHook::Executable(path) => (path.as_str(), vec![kind.as_str()]),
            ClaudeHook::PowerShell(script) => (
                "powershell.exe",
                vec![
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    script.as_str(),
                    kind.as_str(),
                ],
            ),
            ClaudeHook::Sh(script) => ("sh", vec![script.as_str(), kind.as_str()]),
        };
        serde_json::json!({
            "type": "command",
            "command": program,
            "args": args,
            "async": true,
        })
    };
    let group = |matcher: Option<&str>, kind: AgentHookKind| {
        let mut group = serde_json::json!({ "hooks": [command(kind)] });
        if let Some(matcher) = matcher {
            group["matcher"] = matcher.into();
        }
        group
    };
    let mut settings = serde_json::json!({
        "hooks": {
            "SessionStart": [group(None, AgentHookKind::SessionStarted)],
            "UserPromptSubmit": [group(None, AgentHookKind::PromptSubmitted)],
            // Right when Claude asks; its `permission_prompt` notification
            // comes only after a while.
            "PermissionRequest": [group(None, AgentHookKind::NeedsInput)],
            // Questions for the user and plan approval.
            "PreToolUse": [group(Some("AskUserQuestion|ExitPlanMode"), AgentHookKind::NeedsInput)],
            "Notification": [
                group(
                    Some("permission_prompt|elicitation_dialog|agent_needs_input"),
                    AgentHookKind::NeedsInput,
                ),
                group(Some("idle_prompt"), AgentHookKind::Idle),
            ],
            "Stop": [group(None, AgentHookKind::Stopped)],
            "StopFailure": [group(None, AgentHookKind::Stopped)],
        }
    });
    // SOLO: the files Claude edits, so its turns are only what it changed,
    // not what others changed in the folder meanwhile (R3 M5). Only the
    // program reads the file from the hook's input. Not in the background:
    // the report must reach the terminal before the turn's `Stop`.
    if let ClaudeHook::Executable(path) = hook {
        settings["hooks"]["PostToolUse"] = serde_json::json!([{
            "matcher": CLAUDE_EDIT_TOOLS,
            "hooks": [{
                "type": "command",
                "command": path,
                "args": [AGENT_EDIT_REPORT],
            }],
        }]);
        // SOLO: the model Claude Code switched to (`/model`, a fallback, a
        // resumed session; 2.1.251 or later), for the usage bar before the
        // next answer (G89). Only the program reads it from the hook's input.
        // In the background; it prints nothing, which Claude would get as
        // context.
        settings["hooks"]["PostModelSwitch"] = serde_json::json!([{
            "hooks": [{
                "type": "command",
                "command": path,
                "args": [AGENT_MODEL_REPORT],
                "async": true,
            }],
        }]);
        // SOLO: and the file as it is before the edit, for pending changes
        // in folders too big to snapshot. Not in the background: the edit
        // waits for the copy, which never fails it.
        if let Some(groups) = settings["hooks"]["PreToolUse"].as_array_mut() {
            groups.push(serde_json::json!({
                "matcher": CLAUDE_EDIT_TOOLS,
                "hooks": [{
                    "type": "command",
                    "command": path,
                    "args": [AGENT_RECORD_ORIGINAL],
                }],
            }));
        }
    }
    settings
}

/// SOLO: Claude Code's tools that edit files, whose `tool_input` names the
/// file (`file_path`, or `notebook_path`).
const CLAUDE_EDIT_TOOLS: &str = "Edit|Write|MultiEdit|NotebookEdit";

/// SOLO: The kind of an agent report that names a file the agent edited:
/// `OSC 6973 ; agent ; nonce=<nonce> ; edit ; <order> ; <session id> ;
/// <agent> ; <path>`, the path absolute and percent-encoded.
pub const AGENT_EDIT_REPORT: &str = "edit";

/// SOLO: The hook program's argument for keeping a file as it is before an
/// agent's edit tool changes it.
pub const AGENT_RECORD_ORIGINAL: &str = "record";

/// SOLO: The file an agent report (the parameters after its nonce) says the
/// agent edited, if it's an edit report.
pub fn parse_agent_edit(params: &[String]) -> Option<PathBuf> {
    let (kind, rest) = params.split_first()?;
    if kind.trim() != AGENT_EDIT_REPORT || rest.len() < 4 {
        return None;
    }
    percent_decode(&rest[3..].join(";"))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && !is_network_path(path))
}

/// SOLO: The kind of an agent report that the session the agent started in
/// continues one with its conversation (Claude Code's or Codex's
/// SessionStart with `source` `resume` or `fork`): `OSC 6973 ; agent ;
/// nonce=<nonce> ; resumed ; <order> ; <session id> [; <agent>]`, before
/// that session's `start` report. Solo versions that don't know it ignore it
/// (G88).
pub const AGENT_RESUMED_REPORT: &str = "resumed";

/// SOLO: The session an agent report (the parameters after its nonce) says
/// the agent resumed, if it's a resumed report.
pub fn parse_agent_resumed(params: &[String]) -> Option<String> {
    let (kind, rest) = params.split_first()?;
    if kind.trim() != AGENT_RESUMED_REPORT {
        return None;
    }
    rest.get(1)
        .map(|id| id.trim())
        .filter(|id| is_session_id(id))
        .map(str::to_string)
}

/// SOLO: The kind of an agent report on how fast the model answered one
/// request: `OSC 6973 ; agent ; nonce=<nonce> ; response ; <order> ;
/// <session id> ; <agent> ; <measurements>`, the measurements
/// `key=value` pairs separated by `,` (see [`AgentResponse`]).
pub const AGENT_RESPONSE_REPORT: &str = "response";

/// SOLO: How fast an agent's model answered one request, as the agent (or
/// Solo's plugin for it) measured it. Each value may be missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentResponse {
    pub raw_session_id: Option<String>,
    /// `first_token_ms`: from sending the request to its first token.
    pub first_token_ms: Option<u64>,
    /// `output_tokens`: the response's tokens, thinking included.
    pub output_tokens: Option<u64>,
    /// `generation_ms`: from the first token to the last.
    pub generation_ms: Option<u64>,
    /// `effort`: the reasoning effort the request ran at.
    pub effort: Option<String>,
}

impl AgentResponse {
    /// Parses the parameters after the nonce, if it's a response report.
    pub fn parse(params: &[String]) -> Option<Self> {
        let (kind, rest) = params.split_first()?;
        if kind.trim() != AGENT_RESPONSE_REPORT {
            return None;
        }
        let mut response = AgentResponse {
            raw_session_id: rest
                .get(1)
                .map(|id| id.trim())
                .filter(|id| is_session_id(id))
                .map(str::to_string),
            ..Default::default()
        };
        let measurements = rest.get(3..).map(|rest| rest.join(";")).unwrap_or_default();
        for pair in measurements.split(',') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let number = || value.parse::<u64>().ok();
            match key.trim() {
                "first_token_ms" => response.first_token_ms = number(),
                "output_tokens" => response.output_tokens = number(),
                "generation_ms" => response.generation_ms = number(),
                "effort" => {
                    response.effort = ((1..=24).contains(&value.len())
                        && value
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
                    .then(|| value.to_ascii_lowercase())
                }
                _ => {}
            }
        }
        let measured = response.first_token_ms.is_some()
            || response.generation_ms.is_some()
            || response.effort.is_some();
        measured.then_some(response)
    }
}

/// SOLO: The kind of an agent report about how much context Claude Code's
/// session has room for: `OSC 6973 ; agent ; nonce=<nonce> ; context ;
/// <order> ; <session id> ; <agent> ; <key>=<value>,...`, with the fields of
/// [`agent_sessions::ContextReport`].
pub const AGENT_CONTEXT_REPORT: &str = "context";

/// SOLO: What an agent's hook reported about its session's context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentContextReport {
    /// When the hook started (ms since the epoch): hooks run in the
    /// background and can arrive out of order.
    pub sent_at_ms: Option<u64>,
    pub raw_session_id: String,
    pub context: agent_sessions::ContextReport,
}

impl AgentContextReport {
    /// Parses the parameters after the nonce, if it's a context report that
    /// names its session.
    pub fn parse(params: &[String]) -> Option<Self> {
        let (kind, rest) = params.split_first()?;
        if kind.trim() != AGENT_CONTEXT_REPORT {
            return None;
        }
        let raw_session_id = rest.get(1)?.trim();
        if !is_session_id(raw_session_id) {
            return None;
        }
        Some(Self {
            sent_at_ms: rest.first().and_then(|sent_at| sent_at.trim().parse().ok()),
            raw_session_id: raw_session_id.to_string(),
            context: agent_sessions::ContextReport::parse(rest.get(3)?),
        })
    }
}

/// SOLO: The kind of an agent report that the agent switched its model
/// (Claude Code's `PostModelSwitch` hook): `OSC 6973 ; agent ; nonce=<nonce>
/// ; model ; <order> ; <session id> ; <agent> ; <model id>` (G89).
pub const AGENT_MODEL_REPORT: &str = "model";

/// SOLO: The model an agent switched to, as its hook reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelSwitch {
    /// When the hook started (ms since the epoch): hooks run in the
    /// background and can arrive out of order.
    pub sent_at_ms: Option<u64>,
    pub session_id: Option<AgentSessionId>,
    pub raw_session_id: Option<String>,
    /// The model's id (`claude-opus-5-6`, `claude-sonnet-4-5[1m]`).
    pub model: String,
}

impl AgentModelSwitch {
    /// Parses the parameters after the nonce, if it's a model report with a
    /// model id: up to 128 ASCII letters, digits, `-`, `_`, `.`, `:`, `@`,
    /// `/`, `[` or `]`.
    pub fn parse(params: &[String]) -> Option<Self> {
        let (kind, rest) = params.split_first()?;
        if kind.trim() != AGENT_MODEL_REPORT {
            return None;
        }
        let model = rest.get(3..)?.join(";");
        let model = model.trim();
        let is_model = (1..=128).contains(&model.len())
            && model.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '-' | '_' | '.' | ':' | '@' | '/' | '[' | ']')
            });
        if !is_model {
            return None;
        }
        let raw_session_id = rest
            .get(1)
            .map(|id| id.trim())
            .filter(|id| is_session_id(id))
            .map(str::to_string);
        Some(Self {
            sent_at_ms: rest.first().and_then(|sent_at| sent_at.trim().parse().ok()),
            session_id: raw_session_id.as_deref().and_then(AgentSessionId::parse),
            raw_session_id,
            model: model.to_string(),
        })
    }
}

/// SOLO: The kind of the report of what Claude Code listed in the
/// background when it stopped: `OSC 6973 ; agent ; nonce=<nonce> ; tasks ;
/// <order> ; <session id> ; <agent> ; <count> ; <type>:<status>,...`, sent by
/// Solo's hook right before the `wait` or `stop` it explains, with the same
/// order (see [`AgentBackgroundTasks`]).
pub const AGENT_TASKS_REPORT: &str = "tasks";

/// SOLO: The statuses of a background task that has ended; any other counts
/// as going on. Kept in step with the hook program's (`solo_agent_hook`).
pub const ENDED_TASK_STATUSES: [&str; 6] = [
    "completed",
    "failed",
    "killed",
    "stopped",
    "cancelled",
    "canceled",
];

/// SOLO: The types of background task that start a new turn, reported by a
/// prompt (`UserPromptSubmit`), when they wake Claude Code: per its hooks
/// documentation, a background subagent reporting back. A wait for others
/// (commands, monitors, workflows, ...) also goes by the agent's output.
///
/// A command or monitor that ends wakes Claude Code with a task
/// notification too, and one such wake was seen reported as a prompt; but
/// it isn't documented for them, and guessing wrong costs more one way than
/// the other. Listed here without that report, a command running longer
/// than 10 minutes would show idle while Claude waits for it, and the turn
/// it wakes for would show neither working nor a notification. Left out
/// while it has that report, the wait just ends later: 10 minutes after
/// Claude's last output (the summary it shows when you come back, the keys
/// you type) instead of after its report. So they're left out until it's
/// seen that each wake of theirs is reported.
pub const TASKS_WAKING_WITH_A_PROMPT: [&str; 1] = ["subagent"];

/// SOLO: The most tasks a background-tasks report lists.
const MAX_LISTED_TASKS: usize = 20;

/// SOLO: What Claude Code listed in the background when it stopped: each
/// task's type and status, as its hook reported them, and how many there
/// were (more than are listed, when there were many).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentBackgroundTasks {
    /// The order of the report, the same as the `wait` or `stop` it explains.
    pub sent_at_ms: Option<u64>,
    pub raw_session_id: Option<String>,
    pub count: usize,
    /// Each task's type and status.
    pub tasks: Vec<(String, String)>,
}

impl AgentBackgroundTasks {
    /// Parses the parameters after the nonce, if it's a background-tasks
    /// report.
    pub fn parse(params: &[String]) -> Option<Self> {
        let (kind, rest) = params.split_first()?;
        if kind.trim() != AGENT_TASKS_REPORT {
            return None;
        }
        let count = rest.get(3)?.trim().parse::<usize>().ok()?;
        let listed = rest.get(4..).map(|rest| rest.join(";")).unwrap_or_default();
        let clean = |text: &str| -> String {
            let text: String = text
                .trim()
                .chars()
                .filter(|&c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '?'))
                .take(32)
                .collect();
            if text.is_empty() {
                "?".to_string()
            } else {
                text
            }
        };
        let tasks: Vec<(String, String)> = listed
            .split(',')
            .filter(|task| !task.trim().is_empty())
            .take(MAX_LISTED_TASKS)
            .map(|task| match task.split_once(':') {
                Some((kind, status)) => (clean(kind), clean(status)),
                None => (clean(task), "?".to_string()),
            })
            .collect();
        Some(Self {
            sent_at_ms: rest.first().and_then(|sent_at| sent_at.trim().parse().ok()),
            raw_session_id: rest
                .get(1)
                .map(|id| id.trim())
                .filter(|id| is_session_id(id))
                .map(str::to_string),
            count: count.max(tasks.len()),
            tasks,
        })
    }

    /// Whether a task with `status` has ended.
    pub fn is_ended(status: &str) -> bool {
        ENDED_TASK_STATUSES.contains(&status.trim().to_ascii_lowercase().as_str())
    }

    /// Whether any task still goes on, as far as the statuses tell (one not
    /// listed may).
    pub fn any_in_progress(&self) -> bool {
        self.count > self.tasks.len()
            || self.tasks.iter().any(|(_, status)| !Self::is_ended(status))
    }

    /// Whether every task that goes on starts a new turn with a prompt when
    /// it wakes the agent (see [`TASKS_WAKING_WITH_A_PROMPT`]); not when one
    /// isn't listed.
    pub fn all_wake_with_a_prompt(&self) -> bool {
        self.count <= self.tasks.len()
            && self
                .tasks
                .iter()
                .filter(|(_, status)| !Self::is_ended(status))
                .all(|(kind, _)| TASKS_WAKING_WITH_A_PROMPT.contains(&kind.as_str()))
    }

    /// The tasks as `<type>:<status>,...`, and `(+N)` for those not listed.
    pub fn summary(&self) -> String {
        let mut summary = self
            .tasks
            .iter()
            .map(|(kind, status)| format!("{kind}:{status}"))
            .collect::<Vec<_>>()
            .join(",");
        if self.count > self.tasks.len() {
            summary = format!("{summary} (+{})", self.count - self.tasks.len());
        }
        summary
    }
}

/// SOLO: What an AI agent's hook reported it's doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHookKind {
    /// A session started or resumed; the agent waits for a prompt.
    SessionStarted,
    /// The user submitted a prompt: a turn starts.
    PromptSubmitted,
    /// The agent asks for permission or an answer.
    NeedsInput,
    /// The agent finished its turn.
    Stopped,
    /// The agent finished a while ago and is still waiting for a prompt.
    Idle,
    /// SOLO: The agent ended its turn's answer, but work it started in the
    /// background (Claude Code's background commands and subagents) goes on
    /// and starts the agent again when it finishes: the turn isn't over.
    BackgroundWait,
}

impl AgentHookKind {
    const ALL: [AgentHookKind; 6] = [
        AgentHookKind::SessionStarted,
        AgentHookKind::PromptSubmitted,
        AgentHookKind::NeedsInput,
        AgentHookKind::Stopped,
        AgentHookKind::Idle,
        AgentHookKind::BackgroundWait,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentHookKind::SessionStarted => "start",
            AgentHookKind::PromptSubmitted => "prompt",
            AgentHookKind::NeedsInput => "input",
            AgentHookKind::Stopped => "stop",
            AgentHookKind::Idle => "idle",
            AgentHookKind::BackgroundWait => "wait",
        }
    }

    /// A kind by its name, or by the state it leads to (`working`,
    /// `blocked`), as other tools name them.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "working" => Some(AgentHookKind::PromptSubmitted),
            "blocked" => Some(AgentHookKind::NeedsInput),
            text => AgentHookKind::ALL
                .into_iter()
                .find(|candidate| candidate.as_str() == text),
        }
    }
}

/// SOLO: The first parameter of an agent report, before the terminal's nonce.
pub const AGENT_REPORT_NONCE_PREFIX: &str = "nonce=";

/// SOLO: A report from an AI agent's hook, sent as
/// `OSC 6973 ; agent ; nonce=<nonce> ; <kind> [; <order> [; <session id> [; <agent>]]]`
/// (documented in docs/agent-status-protocol.md). [`AgentHook::parse`] takes
/// the parameters after the nonce, see
/// [`ShellIntegration::authenticate_agent_report`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentHook {
    pub kind: AgentHookKind,
    /// When the hook started (ms since the epoch), or any number that grows
    /// with each report. Hooks run in the background and can arrive out of
    /// order.
    pub sent_at_ms: Option<u64>,
    /// The agent's session (Claude Code's `session_id`), which tells which
    /// transcript is this terminal's.
    pub session_id: Option<AgentSessionId>,
    /// SOLO: The session id as reported, for agents whose ids aren't UUIDs
    /// (OpenCode's `ses_...`): up to 128 letters, digits, `-` or `_`.
    pub raw_session_id: Option<String>,
    /// What the agent calls itself, for programs Solo doesn't know as agents.
    pub agent: Option<String>,
    /// Where the agent works, which can differ from where the shell is (a
    /// session resumed from another folder, say).
    pub working_directory: Option<PathBuf>,
    /// SOLO: What Claude Code listed in the background with this `wait` or
    /// `stop`, from the report right before it; `None` without one (from an
    /// older hook, or another agent).
    pub background_tasks: Option<AgentBackgroundTasks>,
}

/// Longest agent name a report can give.
const MAX_AGENT_NAME_CHARS: usize = 40;

impl AgentHook {
    /// Parses the parameters after `agent`.
    pub fn parse(params: &[String]) -> Option<Self> {
        let (kind, rest) = params.split_first()?;
        let kind = AgentHookKind::parse(kind)?;
        let sent_at_ms = rest.first().and_then(|sent_at| sent_at.trim().parse().ok());
        let raw_session_id = rest
            .get(1)
            .map(|id| id.trim())
            .filter(|id| is_session_id(id))
            .map(str::to_string);
        let session_id = raw_session_id.as_deref().and_then(AgentSessionId::parse);
        let agent = rest
            .get(2)
            .map(|name| name.trim())
            .filter(|name| {
                !name.is_empty()
                    && name.chars().count() <= MAX_AGENT_NAME_CHARS
                    && name.chars().all(|character| {
                        character.is_alphanumeric() || matches!(character, '-' | '_' | '.' | ' ')
                    })
            })
            .map(str::to_string);
        // Percent-encoded, and last, so a `;` in it can't move the others.
        // Not a network path: Solo runs git there.
        let working_directory = (rest.len() > 3)
            .then(|| rest[3..].join(";"))
            .and_then(|encoded| percent_decode(&encoded))
            .map(PathBuf::from)
            .filter(|directory| directory.is_absolute() && !is_network_path(directory));
        Some(Self {
            kind,
            sent_at_ms,
            session_id,
            raw_session_id,
            agent,
            working_directory,
            background_tasks: None,
        })
    }

    /// SOLO: Takes `tasks`, the background-tasks report that came right
    /// before this one, if it explains it: a `wait` or `stop` with the same
    /// order and session.
    pub fn explained_by(mut self, tasks: Option<AgentBackgroundTasks>) -> Self {
        self.background_tasks = tasks.filter(|tasks| {
            matches!(
                self.kind,
                AgentHookKind::BackgroundWait | AgentHookKind::Stopped
            ) && tasks.sent_at_ms.is_some()
                && tasks.sent_at_ms == self.sent_at_ms
                && tasks.raw_session_id == self.raw_session_id
        });
        self
    }
}

pub use agent_sessions::is_network_path;

/// SOLO: Whether `id` can be an agent's session id: up to 128 letters,
/// digits, `-` or `_`.
pub fn is_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// SOLO: `%XX` bytes back, as UTF-8; `None` if it isn't valid.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        if bytes[ix] == b'%' {
            let hex = std::str::from_utf8(bytes.get(ix + 1..ix + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            ix += 3;
        } else {
            decoded.push(bytes[ix]);
            ix += 1;
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    (!decoded.trim().is_empty() && !decoded.chars().any(char::is_control)).then_some(decoded)
}

/// SOLO: An agent session id, a UUID such as
/// `0f6ed4b2-755b-4e18-8bd1-f60252548036`. Kept as a number so hooks stay `Copy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AgentSessionId(pub u128);

impl AgentSessionId {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let groups: Vec<&str> = text.split('-').collect();
        let lengths: Vec<usize> = groups.iter().map(|group| group.len()).collect();
        // SOLO: hex digits only: `from_str_radix` also takes a leading `+`
        // (G88).
        let hex = text.chars().all(|c| c == '-' || c.is_ascii_hexdigit());
        if lengths != [8, 4, 4, 4, 12] || !hex {
            return None;
        }
        u128::from_str_radix(&groups.concat(), 16).ok().map(Self)
    }
}

impl std::fmt::Display for AgentSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hex = format!("{:032x}", self.0);
        write!(
            f,
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }
}

/// One prompt and the command run from it.
///
/// Lines are scrollback rows counted from the top of the history, as reported
/// when each mark arrived.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandBlock {
    /// Row where the prompt starts (OSC 133 A).
    pub prompt_line: usize,
    /// Row where command input starts, after the prompt (OSC 133 B).
    pub input_line: Option<usize>,
    /// Row where the command's output starts (OSC 133 C).
    pub output_line: Option<usize>,
    /// Row the cursor was on when the command finished (OSC 133 D).
    pub end_line: Option<usize>,
    pub exit_code: Option<i32>,
    /// The command line, if the shell reported it (OSC 633 E).
    pub command: Option<String>,
    /// Working directory the shell reported before this prompt.
    pub working_directory: Option<PathBuf>,
    pub started_at: Option<Instant>,
    pub finished_at: Option<Instant>,
}

impl CommandBlock {
    pub fn new(prompt_line: usize, working_directory: Option<PathBuf>) -> Self {
        Self {
            prompt_line,
            input_line: None,
            output_line: None,
            end_line: None,
            exit_code: None,
            command: None,
            working_directory,
            started_at: None,
            finished_at: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.started_at.is_some() && self.finished_at.is_none()
    }
}

/// The terminal's contents and command blocks, saved to show them again after
/// a restart.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Rows of the scrollback, with SGR escapes for their colors.
    pub rows: Vec<String>,
    pub blocks: Vec<SavedCommandBlock>,
}

/// A [`CommandBlock`] in a [`SessionSnapshot`]; lines count from its first row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedCommandBlock {
    pub prompt_line: usize,
    pub input_line: Option<usize>,
    pub output_line: Option<usize>,
    pub end_line: Option<usize>,
    pub exit_code: Option<i32>,
    pub command: Option<String>,
    pub working_directory: Option<PathBuf>,
    pub duration_ms: Option<u64>,
}

/// Command blocks and working directory reported by the shell.
#[derive(Default, Debug)]
pub struct ShellIntegration {
    /// The shell program, as the integration script reported it (OSC 633 P
    /// `Shell`): a path for PowerShell, a name otherwise.
    shell: Option<String>,
    blocks: Vec<CommandBlock>,
    working_directory: Option<PathBuf>,
    /// The nonce the shell was started with ([`SHELL_NONCE_ENV`]), `None` if
    /// Solo didn't integrate it.
    nonce: Option<String>,
    /// The terminal's id ([`TERMINAL_ID_ENV`]).
    terminal_id: Option<String>,
}

impl ShellIntegration {
    pub fn new(nonce: Option<String>) -> Self {
        Self {
            nonce,
            ..Self::default()
        }
    }

    pub fn with_terminal_id(mut self, terminal_id: Option<String>) -> Self {
        self.terminal_id = terminal_id;
        self
    }

    /// The id the terminal's shell got in [`TERMINAL_ID_ENV`].
    pub fn terminal_id(&self) -> Option<&str> {
        self.terminal_id.as_deref()
    }

    /// Whether a sequence came from the shell Solo integrated.
    fn from_integration(&self, nonce: Option<&str>) -> bool {
        self.nonce.is_some() && self.nonce.as_deref() == nonce
    }

    /// SOLO: The parameters of an agent report (`OSC 6973 ; agent ; nonce=<nonce>
    /// ; ...`) after its nonce, if it carries the terminal's
    /// ([`SHELL_NONCE_ENV`]). Anything the terminal shows can print the
    /// sequence, but only programs started in it know the nonce; reports
    /// start turns (git snapshots) and let `solo-cli agent send` type into
    /// the terminal, so others are ignored.
    pub fn authenticate_agent_report<'a>(&self, params: &'a [String]) -> Option<&'a [String]> {
        let (first, rest) = params.split_first()?;
        let key = first.trim().strip_prefix(AGENT_REPORT_NONCE_PREFIX)?;
        let nonce = self.nonce.as_deref()?;
        // SOLO: the agent key ([`AGENT_TOKEN_ENV`]) is what hooks have; the
        // nonce itself only the integration scripts.
        (key == agent_token(nonce) || key == nonce).then_some(rest)
    }

    /// SOLO: Whether Solo integrated the shell (gave it a nonce).
    pub fn is_integrated(&self) -> bool {
        self.nonce.is_some()
    }

    /// Whether the shell has sent any marks, i.e. integration is working.
    pub fn is_active(&self) -> bool {
        !self.blocks.is_empty()
    }

    pub fn blocks(&self) -> &[CommandBlock] {
        &self.blocks
    }

    /// As if the shell reported that `command` started and still runs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn start_command_for_test(&mut self, command: &str) {
        let mut block = CommandBlock::new(0, None);
        block.command = Some(command.to_string());
        block.started_at = Some(Instant::now());
        self.blocks.push(block);
    }

    pub fn shell(&self) -> Option<&str> {
        self.shell.as_deref()
    }

    pub fn working_directory(&self) -> Option<&PathBuf> {
        self.working_directory.as_ref()
    }

    /// Moves every block's lines with `f`, after the grid's rows moved. Blocks
    /// whose prompt has no new line are dropped.
    pub(crate) fn remap_lines(&mut self, f: impl Fn(usize) -> Option<usize>) {
        self.blocks.retain_mut(|block| {
            let Some(prompt_line) = f(block.prompt_line) else {
                return false;
            };
            block.prompt_line = prompt_line;
            block.input_line = block.input_line.and_then(&f);
            block.output_line = block.output_line.and_then(&f);
            block.end_line = block.end_line.and_then(&f);
            true
        });
    }

    /// The blocks whose prompt is on one of `rows`, to be saved with them.
    pub(crate) fn saved_blocks(&self, rows: std::ops::Range<usize>) -> Vec<SavedCommandBlock> {
        let relative = |line: usize| line.checked_sub(rows.start);
        self.blocks
            .iter()
            .filter(|block| rows.contains(&block.prompt_line))
            .map(|block| SavedCommandBlock {
                prompt_line: block.prompt_line - rows.start,
                input_line: block.input_line.and_then(relative),
                output_line: block.output_line.and_then(relative),
                end_line: block.end_line.and_then(relative),
                exit_code: block.exit_code,
                command: block.command.clone(),
                working_directory: block.working_directory.clone(),
                duration_ms: block
                    .started_at
                    .zip(block.finished_at)
                    .map(|(started_at, finished_at)| (finished_at - started_at).as_millis() as u64),
            })
            .collect()
    }

    /// Adds saved blocks in front of the current ones, with `line` giving
    /// where each saved line is now. Blocks that were still running when
    /// saved end at `last_line`.
    pub(crate) fn restore_blocks(
        &mut self,
        saved: &[SavedCommandBlock],
        line: impl Fn(usize) -> usize,
        last_line: usize,
    ) {
        let now = Instant::now();
        let restored = saved.iter().map(|block| {
            // A command still running when saved has no duration to show.
            let started_at = block
                .duration_ms
                .map(|ms| now.checked_sub(Duration::from_millis(ms)).unwrap_or(now));
            CommandBlock {
                prompt_line: line(block.prompt_line),
                input_line: block.input_line.map(&line),
                output_line: block.output_line.map(&line),
                end_line: Some(block.end_line.map_or(last_line, &line)),
                exit_code: block.exit_code,
                command: block.command.clone(),
                working_directory: block.working_directory.clone(),
                started_at,
                finished_at: Some(now),
            }
        });
        let mut blocks: Vec<CommandBlock> = restored.collect();
        blocks.append(&mut self.blocks);
        let excess = blocks.len().saturating_sub(MAX_BLOCKS);
        blocks.drain(..excess);
        self.blocks = blocks;
    }

    pub(crate) fn handle_mark(&mut self, mark: AlacShellMark, line: usize) {
        match mark {
            AlacShellMark::PromptStart => {
                if self.blocks.len() == MAX_BLOCKS {
                    self.blocks.remove(0);
                }
                self.blocks
                    .push(CommandBlock::new(line, self.working_directory.clone()));
            }
            AlacShellMark::CommandStart => {
                if let Some(block) = self.blocks.last_mut() {
                    block.input_line = Some(line);
                }
            }
            AlacShellMark::CommandExecuted => {
                if let Some(block) = self.blocks.last_mut() {
                    block.output_line = Some(line);
                    block.started_at = Some(Instant::now());
                }
            }
            AlacShellMark::CommandFinished { exit_code } => {
                if let Some(block) = self.blocks.last_mut() {
                    block.end_line = Some(line);
                    block.exit_code = exit_code;
                    block.finished_at = Some(Instant::now());
                    if block.started_at.is_none() {
                        block.started_at = block.finished_at;
                    }
                }
            }
            AlacShellMark::CommandLine { command, nonce } => {
                // What re-running a block runs: only from Solo's integration
                // when it has one, not from output that looks like it.
                if self.nonce.is_some() && !self.from_integration(nonce.as_deref()) {
                    return;
                }
                if let Some(block) = self.blocks.last_mut() {
                    block.command = Some(command);
                }
            }
            AlacShellMark::Property { key, value, nonce } => {
                // Completions run this program: only from Solo's integration.
                if key == "Shell" && self.from_integration(nonce.as_deref()) {
                    self.shell = Some(value);
                }
            }
            AlacShellMark::HistoryCleared => {
                self.remap_lines(|block_line| block_line.checked_sub(line));
            }
            AlacShellMark::WorkingDirectory(uri) => {
                if let Some(path) = path_from_file_uri(&uri) {
                    self.working_directory = Some(path);
                }
            }
        }
    }
}

/// Parses `file://host/path` as sent in OSC 7. The host is ignored; Windows
/// paths arrive as `/C:/dir`. SOLO: a network path (`//server/share`) is
/// `None`: anything printed to the terminal can send OSC 7, and looking at
/// the directory would connect to that machine (R3 L-S8).
fn path_from_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?
        .into_owned();
    let bytes = path.as_bytes();
    let is_drive_path = bytes.len() >= 3 && bytes[2] == b':' && bytes[1].is_ascii_alphabetic();
    let path = if is_drive_path {
        PathBuf::from(path[1..].replace('/', "\\"))
    } else {
        PathBuf::from(path)
    };
    let network = is_network_path(&path)
        || path
            .to_str()
            .and_then(|path| path.strip_prefix('/'))
            .is_some_and(|rest| is_network_path(Path::new(rest)));
    (!network).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lists of subcommands each script runs as typed, in the order the
    /// scripts wrap the agents: claude, codex, copilot, pi (and omp).
    fn scripts_subcommand_lists(script: &str) -> Vec<Vec<String>> {
        let words = |text: &str, separator: char| -> Vec<String> {
            text.split(separator)
                .map(|word| word.trim().trim_matches('\'').to_string())
                .filter(|word| !word.is_empty())
                .collect()
        };
        let mut lists = Vec::new();
        let mut lines = script.lines().peekable();
        while let Some(line) = lines.next() {
            let line = line.trim();
            if let Some((_, rest)) = line.split_once("[0])\" -in @(") {
                if let Some((list, _)) = rest.split_once(')') {
                    lists.push(words(list, ','));
                }
            } else if let Some((_, rest)) = line.split_once("contains -- \"$argv[1]\" ") {
                lists.push(words(rest, ' '));
            } else if (line == "case \"${1-}\" in" || line == "case ${1-} in")
                && let Some(next) = lines.peek()
            {
                lists.push(words(next.trim().trim_end_matches(')'), '|'));
            }
        }
        lists
    }

    #[test]
    fn scripts_run_the_same_subcommands_as_typed() {
        let expected = |agent: &str| -> Vec<String> {
            let mut list: Vec<String> = AGENT_SUBCOMMANDS_WITHOUT_SESSION
                .iter()
                .chain(AGENT_SESSIONS_RUN_AS_TYPED)
                .filter(|(name, _)| *name == agent)
                .flat_map(|(_, subcommands)| subcommands.iter().map(|s| s.to_string()))
                .collect();
            list.sort();
            list
        };
        assert_eq!(expected("pi"), expected("omp"));
        for (name, script) in [
            ("powershell.ps1", POWERSHELL_SCRIPT),
            ("bash.sh", BASH_SCRIPT),
            ("integration.zsh", ZSH_SCRIPT),
            ("fish.fish", FISH_SCRIPT),
        ] {
            let lists = scripts_subcommand_lists(script);
            assert_eq!(lists.len(), 4, "{name}: {lists:?}");
            for (agent, list) in ["claude", "codex", "copilot", "pi"].iter().zip(lists) {
                let mut list = list;
                list.sort();
                assert_eq!(list, expected(agent), "{name}, {agent}");
            }
        }
    }

    #[test]
    fn agents_run_without_a_session() {
        assert!(agent_runs_without_session("claude", "doctor"));
        assert!(agent_runs_without_session("claude", "--version"));
        assert!(agent_runs_without_session("codex", "login"));
        assert!(agent_runs_without_session("omp", "install"));
        assert!(agent_runs_without_session("gemini", "-h"));
        assert!(agent_runs_without_session("codex", "-V"));
        assert!(!agent_runs_without_session("aider", "-v"));
        assert!(!agent_runs_without_session("claude", "-v"));
        assert!(!agent_runs_without_session("claude", "attach"));
        assert!(!agent_runs_without_session("claude", "-p"));
        assert!(!agent_runs_without_session("codex", "exec"));
        assert!(!agent_runs_without_session("codex", "resume"));
        // A prompt that happens to start with one: the agents match as typed.
        assert!(!agent_runs_without_session("claude", "Doctor"));
        assert!(!agent_runs_without_session("gemini", "login"));
    }

    /// A POSIX sh to run the sh hook with: on Windows, Git's when it isn't on
    /// PATH (found from `git --exec-path`, `<Git>/mingw64/libexec/git-core`).
    #[allow(clippy::disallowed_methods, reason = "a test looking for a shell")]
    fn posix_sh() -> Option<PathBuf> {
        let works = |sh: &Path| {
            std::process::Command::new(sh)
                .args(["-c", "exit 0"])
                .output()
                .is_ok_and(|output| output.status.success())
        };
        let mut candidates = vec![PathBuf::from("sh")];
        if cfg!(windows)
            && let Ok(output) = std::process::Command::new("git").arg("--exec-path").output()
            && let Some(git) = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
                .ancestors()
                .nth(3)
                .map(Path::to_path_buf)
        {
            candidates.push(git.join("bin").join("sh.exe"));
            candidates.push(git.join("usr").join("bin").join("sh.exe"));
        }
        candidates.into_iter().find(|sh| works(sh))
    }

    /// The sh hook (used when Solo's hook program is missing) tells a stop
    /// with work in the background from one without, as the program does.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test running a short script")]
    fn sh_claude_hook_reports_a_wait_for_background_tasks() {
        use std::io::Write as _;
        let Some(sh) = posix_sh() else {
            eprintln!("no POSIX sh: the sh hook isn't checked");
            return;
        };
        let dir = tempfile::tempdir().expect("no temporary folder");
        let forward = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let script = dir.path().join("claude_hook.sh");
        std::fs::write(&script, CLAUDE_HOOK_SH).expect("failed to write the hook");
        let tty = dir.path().join("tty");
        let report = |argument: &str, input: &str| -> String {
            let mut child = std::process::Command::new(&sh)
                .arg(forward(&script))
                .arg(argument)
                .env("SOLO_AGENT_TOKEN", "abc123")
                .env("SOLO_AGENT_TTY", forward(&tty))
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("failed to run the hook");
            child
                .stdin
                .take()
                .expect("no stdin")
                .write_all(input.as_bytes())
                .expect("failed to write the input");
            assert!(child.wait().expect("the hook didn't end").success());
            let written = std::fs::read_to_string(&tty).expect("nothing written");
            written
                .strip_prefix("\x1b]6973;agent;nonce=abc123;")
                .and_then(|rest| rest.split(';').next())
                .unwrap_or_default()
                .to_string()
        };
        for (argument, input, expected) in [
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"t1","type":"shell","status":"running"}],"session_crons":[]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name": "Stop", "background_tasks": [ {"id": "t1"} ]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[],"session_crons":[{"id":"c1"}]}"#,
                "stop",
            ),
            // SOLO: tasks that ended don't count; ones not known, or
            // without a status, do (G87).
            (
                "stop",
                r#"{"hook_event_name":"Stop","last_assistant_message":"said \"status\": \"running\"","background_tasks":[{"id":"a1","type":"subagent","status":"completed"},{"id":"b1","type":"shell","status":"Killed"}],"session_crons":[]}"#,
                "stop",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"a1","type":"subagent","status":"completed"},{"id":"b1","type":"shell","status":"running"}]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"t1","type":"teammate","status":"paused"}]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"a1","type":"subagent","status":"completed"},{"id":"b1","type":"shell"}]}"#,
                "wait",
            ),
            // Task by task, as the program reads them: a task without a
            // status goes on, even next to one with an ended status; a
            // status is trimmed, and a later one replaces an earlier one;
            // text in other fields, nested objects and lists elsewhere don't
            // count. A list cut short (which the program can't read at all)
            // is a wait here.
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"status":"completed"},{"type":"shell"}]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"shell","status":"  Completed "}]}"#,
                "stop",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"shell","status":null}]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":["t1"]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"shell","command":"echo \"}]{\\\"status\\\":\\\"completed\\\"\"","status":"running"}]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"shell","description":"a ] b } c","status":"failed","meta":{"status":"running"}}]}"#,
                "stop",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"shell","status":"completed","status":7}]}"#,
                "wait",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","tool_input":{"background_tasks":[{"status":"running"}]},"background_tasks":[]}"#,
                "stop",
            ),
            (
                "stop",
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"shell","status":"running""#,
                "wait",
            ),
            (
                "stop",
                "{\n  \"hook_event_name\": \"Stop\",\n  \"background_tasks\": [\n    { \"type\": \"subagent\", \"status\": \"Cancelled\" },\n    { \"type\": \"monitor\", \"status\": \"stopped\" }\n  ]\n}",
                "stop",
            ),
            ("stop", r#"{"hook_event_name":"Stop"}"#, "stop"),
            ("stop", "not JSON", "stop"),
            (
                "stop",
                r#"{"hook_event_name":"StopFailure","background_tasks":[{"id":"t1"}]}"#,
                "stop",
            ),
            (
                "prompt",
                r#"{"hook_event_name":"UserPromptSubmit","background_tasks":[{"id":"t1"}]}"#,
                "prompt",
            ),
        ] {
            assert_eq!(report(argument, input), expected, "{argument} {input}");
        }
    }

    // One test, as the port is process-wide.
    #[test]
    fn terminals_get_the_debugging_port_only_when_it_is_open() {
        let integrated = |env: &mut HashMap<String, String>| {
            integrate_claude_code(cfg!(windows), false, env);
            env.insert("SOLO_CODEX_ARGS".to_string(), "-c\nhooks=x".to_string());
            integrate_browser(cfg!(windows), env);
        };

        set_browser_debugging_port(None);
        let mut env = HashMap::default();
        integrated(&mut env);
        assert!(!env.contains_key("SOLO_BROWSER_CDP"));
        assert!(!env.contains_key("SOLO_CLAUDE_MCP_CONFIG"));
        assert_eq!(env["SOLO_CODEX_ARGS"], "-c\nhooks=x");

        // With the port open: the endpoint only. No Playwright server for
        // Claude Code or Codex (it needed Node.js); they use Solo's tools.
        set_browser_debugging_port(Some(51234));
        let mut env = HashMap::default();
        integrated(&mut env);
        set_browser_debugging_port(None);
        assert_eq!(env["SOLO_BROWSER_CDP"], "http://127.0.0.1:51234");
        assert!(!env.contains_key("SOLO_CLAUDE_MCP_CONFIG"));
        assert_eq!(env["SOLO_CODEX_ARGS"], "-c\nhooks=x");
    }

    /// The bash wrapper passes the MCP config (Solo's IDE and browser tools) to `claude` only when
    /// there is one. Runs a fake `claude`: PATH holds nothing else.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test waiting for a short shell script"
    )]
    fn bash_wrapper_adds_the_mcp_config() {
        // Not WSL's bash in System32: it has its own file system.
        let Some(bash) = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| !dir.to_string_lossy().to_lowercase().contains("system32"))
                .map(|dir| dir.join(if cfg!(windows) { "bash.exe" } else { "bash" }))
                .find(|bash| bash.is_file())
        }) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("claude");
        std::fs::write(&fake, "#!/bin/sh\necho \"ARGS: $*\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = dir.path().join("integration.sh");
        std::fs::write(&script, BASH_SCRIPT).unwrap();
        let settings = dir.path().join("settings.json");
        let mcp = dir.path().join("mcp.json");
        std::fs::write(&settings, "{}").unwrap();
        std::fs::write(&mcp, "{}").unwrap();
        let posix = |path: &Path| {
            let path = path.to_string_lossy().replace('\\', "/");
            match path.split_once(":/") {
                Some((drive, rest)) if cfg!(windows) && drive.len() == 1 => {
                    format!("/{}/{rest}", drive.to_ascii_lowercase())
                }
                _ => path,
            }
        };
        let run = |with_mcp: bool| {
            let mut command = std::process::Command::new(&bash);
            command
                .env_clear()
                .env("PATH", posix(&bin))
                .env("SOLO_CLAUDE_SETTINGS", posix(&settings))
                .args(["--norc", "--noprofile", "-c"])
                .arg(format!(
                    "source '{}'; [ \"$(command -v claude)\" = claude ] && claude hi",
                    posix(&script)
                ));
            if with_mcp {
                command.env("SOLO_CLAUDE_MCP_CONFIG", posix(&mcp));
            }
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            stdout
                .lines()
                .find_map(|line| line.split_once("ARGS: ").map(|(_, args)| args.to_string()))
                .unwrap_or_default()
        };
        let with = run(true);
        if with.is_empty() {
            // This bash can't run the fake (e.g. WSL's bash.exe): nothing to check.
            return;
        }
        assert_eq!(
            with,
            format!(
                "--mcp-config {} --settings {} hi",
                posix(&mcp),
                posix(&settings)
            )
        );
        assert_eq!(run(false), format!("--settings {} hi", posix(&settings)));
    }

    #[test]
    fn cite_paths_prompt_survives_cmd_exe() {
        assert!(CLAUDE_CITE_PATHS_PROMPT.is_ascii());
        for forbidden in ['%', '&', '^', '"', '<', '>', '|', '!', '\n', '\r', '\''] {
            assert!(
                !CLAUDE_CITE_PATHS_PROMPT.contains(forbidden),
                "{forbidden:?} would be rewritten by cmd.exe"
            );
        }
    }

    #[test]
    fn inherited_cite_paths_prompt_is_cleared_when_off() {
        let inherited = || {
            let mut env = HashMap::default();
            env.insert(
                "SOLO_CLAUDE_APPEND_PROMPT".to_string(),
                "from the parent Solo".to_string(),
            );
            env
        };
        let mut env = inherited();
        integrate_claude_code(cfg!(windows), false, &mut env);
        assert!(!env.contains_key("SOLO_CLAUDE_APPEND_PROMPT"), "{env:?}");

        let mut env = inherited();
        clear_claude_cite_paths(&mut env);
        assert!(!env.contains_key("SOLO_CLAUDE_APPEND_PROMPT"), "{env:?}");

        let mut env = inherited();
        integrate_claude_code(cfg!(windows), true, &mut env);
        assert_eq!(env["SOLO_CLAUDE_APPEND_PROMPT"], CLAUDE_CITE_PATHS_PROMPT);
    }

    #[test]
    fn claude_gets_the_cite_paths_prompt_only_when_asked() {
        let mut env = HashMap::default();
        integrate_claude_code(cfg!(windows), false, &mut env);
        assert!(env.contains_key("SOLO_CLAUDE_SETTINGS"));
        assert!(!env.contains_key("SOLO_CLAUDE_APPEND_PROMPT"), "{env:?}");

        let mut env = HashMap::default();
        integrate_claude_code(cfg!(windows), true, &mut env);
        assert!(env.contains_key("SOLO_CLAUDE_SETTINGS"));
        assert_eq!(env["SOLO_CLAUDE_APPEND_PROMPT"], CLAUDE_CITE_PATHS_PROMPT);
    }

    /// Runs `claude <args>` through a wrapper script in `shell` with a fake
    /// `claude` that prints each argument on its own line (`ARG:<text>`),
    /// and returns those arguments. None when the shell isn't there.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test waiting for a short shell script"
    )]
    fn run_posix_claude_wrapper(
        shell: &str,
        prompt: Option<&str>,
        args: &[&str],
    ) -> Option<Vec<String>> {
        // Not WSL's bash in System32: it has its own file system.
        let program = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| !dir.to_string_lossy().to_lowercase().contains("system32"))
                .map(|dir| {
                    dir.join(if cfg!(windows) {
                        format!("{shell}.exe")
                    } else {
                        shell.to_string()
                    })
                })
                .find(|program| program.is_file())
        })?;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("claude");
        std::fs::write(
            &fake,
            "#!/bin/sh\nfor a in \"$@\"; do echo \"ARG:$a\"; done\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let posix = |path: &Path| {
            let path = path.to_string_lossy().replace('\\', "/");
            match path.split_once(":/") {
                Some((drive, rest)) if cfg!(windows) && drive.len() == 1 => {
                    format!("/{}/{rest}", drive.to_ascii_lowercase())
                }
                _ => path,
            }
        };
        let settings = dir.path().join("settings.json");
        std::fs::write(&settings, "{}").unwrap();
        let (script_text, file_name) = match shell {
            "bash" => (BASH_SCRIPT, "integration.sh"),
            "zsh" => (ZSH_SCRIPT, "integration.zsh"),
            _ => (FISH_SCRIPT, "integration.fish"),
        };
        let script = dir.path().join(file_name);
        std::fs::write(&script, script_text).unwrap();
        let quoted_args = args
            .iter()
            .map(|arg| format!("'{arg}'"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut command = std::process::Command::new(&program);
        command
            .env_clear()
            .env("PATH", posix(&bin))
            .env("SOLO_CLAUDE_SETTINGS", posix(&settings));
        if let Some(prompt) = prompt {
            command.env("SOLO_CLAUDE_APPEND_PROMPT", prompt);
        }
        let line = format!("source '{}'; claude {quoted_args}", posix(&script));
        match shell {
            "bash" => command.args(["--norc", "--noprofile", "-c"]),
            "zsh" => command.args(["-f", "-c"]),
            _ => command.args(["--no-config", "-c"]),
        }
        .arg(line);
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let found: Vec<String> = stdout
            .lines()
            // The script's own escape sequence can come first on a line.
            .filter_map(|line| line.split_once("ARG:").map(|(_, rest)| rest.to_string()))
            .collect();
        // This shell can't run the fake (e.g. WSL's bash.exe): nothing to check.
        (!found.is_empty()).then_some(found)
    }

    /// The same for Windows PowerShell, through a fake `claude.cmd`, which
    /// runs the way an npm-installed claude does: through cmd.exe. Returns
    /// the line cmd.exe was given.
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods, reason = "a test running a short script")]
    fn run_powershell_cmd_claude(prompt: Option<&str>, args: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("claude.cmd"), "@echo ARGS: %*\r\n").unwrap();
        let script = dir.path().join("integration.ps1");
        std::fs::write(&script, POWERSHELL_SCRIPT).unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(&settings, "{}").unwrap();
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let mut command = std::process::Command::new("powershell.exe");
        command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
            ])
            .arg("-Command")
            .arg(format!(
                "{}; claude {args}",
                powershell_load_command(&script.to_string_lossy().replace('\\', "/"))
            ))
            .env("PATH", format!(r"{};{system}\System32", bin.display()))
            .env(SHELL_NONCE_ENV, "n1")
            .env("SOLO_CLAUDE_SETTINGS", &settings)
            .env_remove("SOLO_CLAUDE_MCP_CONFIG")
            .env_remove("SOLO_CLAUDE_APPEND_PROMPT");
        if let Some(prompt) = prompt {
            command.env("SOLO_CLAUDE_APPEND_PROMPT", prompt);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        stdout
            .lines()
            .find_map(|line| {
                line.split_once("ARGS: ")
                    .map(|(_, rest)| rest.trim_end().to_string())
            })
            .unwrap_or_else(|| {
                panic!(
                    "no ARGS in {stdout:?} {}",
                    String::from_utf8_lossy(&output.stderr)
                )
            })
    }

    const OWN_PROMPT_OPTIONS: [&str; 8] = [
        "--append-system-prompt",
        "--append-system-prompt=mine",
        "--append-system-prompt-file",
        "--append-system-prompt-file=mine.txt",
        "--system-prompt",
        "--system-prompt=mine",
        "--system-prompt-file",
        "--system-prompt-file=mine.txt",
    ];

    #[test]
    fn posix_wrappers_add_the_cite_paths_prompt_only_when_asked() {
        for shell in ["bash", "zsh", "fish"] {
            // Off: the arguments are what they were.
            let Some(off) = run_posix_claude_wrapper(shell, None, &["hi"]) else {
                continue;
            };
            assert_eq!(off.len(), 3, "{shell}: {off:?}");
            assert_eq!(off[0], "--settings", "{shell}: {off:?}");
            assert_eq!(off[2], "hi", "{shell}: {off:?}");

            // On: one more option with the sentence as one argument.
            let on =
                run_posix_claude_wrapper(shell, Some(CLAUDE_CITE_PATHS_PROMPT), &["hi"]).unwrap();
            // (Each run has a folder of its own, so the settings path differs.)
            assert_eq!(on.len(), 5, "{shell}: {on:?}");
            assert_eq!(on[0], "--settings", "{shell}");
            assert!(on[1].ends_with("settings.json"), "{shell}: {on:?}");
            assert_eq!(
                on[2..].to_vec(),
                vec![
                    "--append-system-prompt".to_string(),
                    CLAUDE_CITE_PATHS_PROMPT.to_string(),
                    "hi".to_string(),
                ],
                "{shell}"
            );

            // The user's own prompt options stay alone; the hooks still go in.
            for option in OWN_PROMPT_OPTIONS {
                let own = run_posix_claude_wrapper(
                    shell,
                    Some(CLAUDE_CITE_PATHS_PROMPT),
                    &[option, "x", "hi"],
                )
                .unwrap();
                assert_eq!(own[0], "--settings", "{shell} {option}: {own:?}");
                assert_eq!(
                    own[2..].to_vec(),
                    vec![option.to_string(), "x".to_string(), "hi".to_string()],
                    "{shell} {option}"
                );
            }

            // Runs as typed: no hooks, no prompt.
            for typed in [
                vec!["mcp", "list"],
                vec!["--settings", "s.json", "hi"],
                vec!["--bg", "hi"],
            ] {
                let as_typed =
                    run_posix_claude_wrapper(shell, Some(CLAUDE_CITE_PATHS_PROMPT), &typed)
                        .unwrap();
                assert_eq!(as_typed, typed, "{shell}");
            }
        }
    }

    #[test]
    #[cfg(windows)]
    fn powershell_wrapper_adds_the_cite_paths_prompt_only_when_asked() {
        let off = run_powershell_cmd_claude(None, "hi");
        assert!(off.contains("--settings ") && off.ends_with(" hi"), "{off}");
        assert!(!off.contains("append-system-prompt"), "{off}");

        // The sentence reaches cmd.exe whole, in quotes, as one argument.
        let on = run_powershell_cmd_claude(Some(CLAUDE_CITE_PATHS_PROMPT), "hi");
        assert!(
            on.ends_with(&format!(
                "--append-system-prompt \"{CLAUDE_CITE_PATHS_PROMPT}\" hi"
            )),
            "{on}"
        );

        for option in OWN_PROMPT_OPTIONS {
            let own =
                run_powershell_cmd_claude(Some(CLAUDE_CITE_PATHS_PROMPT), &format!("{option} x hi"));
            assert!(own.contains("--settings "), "{option}: {own}");
            assert!(!own.contains(CLAUDE_CITE_PATHS_PROMPT), "{option}: {own}");
            assert!(own.ends_with(&format!("{option} x hi")), "{option}: {own}");
        }

        for typed in ["mcp list", "--settings s.json hi", "--bg hi"] {
            let as_typed = run_powershell_cmd_claude(Some(CLAUDE_CITE_PATHS_PROMPT), typed);
            assert_eq!(as_typed, typed);
        }
    }

    #[test]
    fn scripts_go_to_solos_data_folder_unless_packaged() {
        let data = PathBuf::from(r"C:\Users\me\AppData\Local\Solo");
        let package = PathBuf::from(
            r"C:\Users\me\AppData\Local\Packages\lucas9801.SoloCode_x\LocalCache\Solo",
        );
        assert_eq!(
            windows_scripts_dir(None, data.clone()),
            data.join("solo-shell-integration")
        );
        // The Store's package folder, as before.
        assert_eq!(
            windows_scripts_dir(Some(package.clone()), data),
            package.join("solo-shell-integration")
        );

        // The temp dir's old folder gets copies while it's there, unless
        // Solo is packaged (it never used it).
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("data").join("solo-shell-integration");
        assert_eq!(legacy_dir_for(false, temp.path(), &primary), None);
        let old = temp.path().join("solo-shell-integration");
        std::fs::create_dir_all(&old).unwrap();
        assert_eq!(
            legacy_dir_for(false, temp.path(), &primary),
            Some(old.clone())
        );
        assert_eq!(legacy_dir_for(true, temp.path(), &primary), None);
        assert_eq!(legacy_dir_for(false, temp.path(), &old), None);
    }

    #[test]
    fn missing_files_are_written_again() {
        // Files of this test's own: other tests use the shared ones.
        let path =
            PathBuf::from(write_script("restore-test/settings.json", "{\"hooks\": {}}").unwrap());
        let plugin = PathBuf::from(write_script("restore-test/plugin/a.js", "a").unwrap());
        // Its whole folder is gone, as after a cleaner.
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        restore_missing_files(false);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"hooks\": {}}");
        assert_eq!(std::fs::read_to_string(&plugin).unwrap(), "a");
    }

    /// Runs `claude hi` with a fake `claude` in Solo's PowerShell
    /// integration, whose settings file is gone; `restore` answers the
    /// wrapper's request to write it again. Returns stdout and stderr.
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods, reason = "a test running a short script")]
    fn run_powershell_claude(settings: &str, restore: impl FnOnce()) -> (String, String) {
        use std::io::Read as _;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("claude.cmd"), "@echo ARGS: %*\r\n").unwrap();
        let script = dir.path().join("integration.ps1");
        std::fs::write(&script, POWERSHELL_SCRIPT).unwrap();
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let mut child = std::process::Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
            ])
            .arg("-Command")
            .arg(format!(
                "{}; claude hi",
                powershell_load_command(&script.to_string_lossy().replace('\\', "/"))
            ))
            .env("PATH", format!(r"{};{system}\System32", bin.display()))
            .env(SHELL_NONCE_ENV, "n1")
            .env("SOLO_CLAUDE_SETTINGS", settings)
            .env_remove("SOLO_CLAUDE_MCP_CONFIG")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout_pipe = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let stderr_reader = std::thread::spawn(move || {
            let mut stderr = String::new();
            stderr_pipe.read_to_string(&mut stderr).ok();
            stderr
        });
        let mut stdout = Vec::new();
        let mut restore = Some(restore);
        let mut buffer = [0u8; 4096];
        loop {
            let read = stdout_pipe.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            stdout.extend_from_slice(&buffer[..read]);
            if String::from_utf8_lossy(&stdout).contains("nonce=n1;restore-files")
                && let Some(restore) = restore.take()
            {
                restore();
            }
        }
        child.wait().unwrap();
        (
            String::from_utf8_lossy(&stdout).into_owned(),
            stderr_reader.join().unwrap(),
        )
    }

    #[test]
    #[cfg(windows)]
    fn powershell_wrapper_gets_deleted_hook_settings_written_again() {
        // A settings file of this test's own: other tests use the shared one.
        let settings = write_script("restore-test-powershell/claude-settings.json", "{}").unwrap();
        std::fs::remove_file(&settings).unwrap();
        // Solo answers the wrapper's request.
        let (stdout, stderr) = run_powershell_claude(&settings, || {
            restore_missing_files(true);
        });
        let args = stdout
            .lines()
            .find_map(|line| {
                line.split_once("ARGS: ")
                    .map(|(_, args)| args.trim().to_string())
            })
            .unwrap_or_default();
        assert_eq!(
            args,
            format!("--settings {settings} hi"),
            "{stdout}{stderr}"
        );
        assert!(!stdout.contains("no-hooks"), "{stdout}");
        assert!(!stderr.contains("without status reports"), "{stderr}");
    }

    /// SOLO: which codex the wrapper runs: the .ps1 beside a .cmd shim in
    /// the folder PATH finds codex in first (npm's), never one further on
    /// PATH in place of the user's own earlier wrapper.
    #[test]
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods, reason = "a test running a short script")]
    fn powershell_codex_wrapper_keeps_to_the_first_folder() {
        let run = |folders: &[&[(&str, &str)]]| -> String {
            let dir = tempfile::tempdir().unwrap();
            let mut path = Vec::new();
            for (ix, files) in folders.iter().enumerate() {
                let folder = dir.path().join(format!("bin{ix}"));
                std::fs::create_dir_all(&folder).unwrap();
                for (name, contents) in *files {
                    std::fs::write(folder.join(name), contents).unwrap();
                }
                path.push(folder.display().to_string());
            }
            let script = dir.path().join("integration.ps1");
            std::fs::write(&script, POWERSHELL_SCRIPT).unwrap();
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
            path.push(format!(r"{system}\System32"));
            let output = std::process::Command::new("powershell.exe")
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                ])
                .arg("-Command")
                .arg(format!(
                    "{}; codex hi",
                    powershell_load_command(&script.to_string_lossy().replace('\\', "/"))
                ))
                .env("PATH", path.join(";"))
                .env(SHELL_NONCE_ENV, "n1")
                .env("SOLO_CODEX_ARGS", "-c\nhooks.x=1")
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        // npm's: codex.cmd and codex.ps1 side by side: the .ps1, with hooks.
        let npm: &[(&str, &str)] = &[
            ("codex.cmd", "@echo NPM-CMD %*\r\n"),
            ("codex.ps1", "Write-Output \"NPM-PS1 $args\"\r\n"),
        ];
        let out = run(&[npm]);
        assert!(out.contains("NPM-PS1 -c hooks.x=1 hi"), "{out}");
        // The user's own codex.cmd earlier on PATH runs, as typed.
        let own: &[(&str, &str)] = &[("codex.cmd", "@echo OWN-CMD %*\r\n")];
        let out = run(&[own, npm]);
        assert!(out.contains("OWN-CMD"), "{out}");
        assert!(!out.contains("NPM-PS1"), "{out}");
    }

    /// SOLO: the codex wrapper tells Solo when it starts Codex with Solo's
    /// hooks, which report nothing before its first turn (G88).
    #[test]
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods, reason = "a test running a short script")]
    fn powershell_codex_wrapper_says_it_has_hooks() {
        let run = |codex_args: &str, command: &str| -> String {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let codex = "Write-Output \"CODEX $args\"\r\n";
            std::fs::write(bin.join("codex.ps1"), codex).unwrap();
            let script = dir.path().join("integration.ps1");
            std::fs::write(&script, POWERSHELL_SCRIPT).unwrap();
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
            let output = std::process::Command::new("powershell.exe")
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                ])
                .arg("-Command")
                .arg(format!(
                    "{}; {command}",
                    powershell_load_command(&script.to_string_lossy().replace('\\', "/"))
                ))
                .env("PATH", format!(r"{};{system}\System32", bin.display()))
                .env(SHELL_NONCE_ENV, "n1")
                .env("SOLO_CODEX_ARGS", codex_args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let hooked = "\x1b]6973;agent;nonce=n1;hooked;codex\x07";
        let out = run("-c\nhooks.SessionStart=x", "codex hi");
        assert!(out.contains(hooked), "{out}");
        assert!(out.contains("CODEX -c hooks.SessionStart=x hi"), "{out}");
        // A command that doesn't run a session runs as typed, without them.
        let out = run("-c\nhooks.SessionStart=x", "codex login");
        assert!(!out.contains(hooked), "{out}");
        assert!(out.contains("CODEX login"), "{out}");
        // Only the solo-cli instructions: no hooks.
        let out = run("-c\ndeveloper_instructions='x'", "codex hi");
        assert!(!out.contains(hooked), "{out}");
        assert!(out.contains("CODEX -c developer_instructions='x' hi"), "{out}");
    }

    #[test]
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods, reason = "a test running a short script")]
    fn powershell_wrapper_says_briefly_that_an_agent_is_not_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("integration.ps1");
        std::fs::write(&script, POWERSHELL_SCRIPT).unwrap();
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
            ])
            .arg("-Command")
            .arg(format!(
                "{}; $Global:LASTEXITCODE = 0; claude hi; Write-Output \"exit=$LASTEXITCODE wrapped=$__SoloWrappedExitCode\"",
                powershell_load_command(&script.to_string_lossy().replace('\\', "/"))
            ))
            // No claude anywhere on PATH.
            .env("PATH", format!(r"{system}\System32"))
            .env(SHELL_NONCE_ENV, "n1")
            .env("SOLO_CLAUDE_SETTINGS", dir.path().join("settings.json"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.trim(),
            "claude: command not found (it isn't on PATH)",
            "{stdout}"
        );
        assert!(stdout.contains("exit=1 wrapped=1"), "{stdout}{stderr}");
    }

    #[test]
    #[cfg(windows)]
    fn powershell_wrapper_says_when_hook_settings_cant_be_restored() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("claude-settings-gone.json");
        // Nobody answers the wrapper's request.
        let (stdout, stderr) = run_powershell_claude(&settings.to_string_lossy(), || {});
        assert!(stdout.contains("ARGS: hi"), "{stdout}{stderr}");
        assert!(!stdout.contains("--settings"), "{stdout}");
        assert!(
            stdout.contains("\x1b]6973;agent;nonce=n1;no-hooks;claude\x07"),
            "{stdout:?}"
        );
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.contains("without status reports"))
                .collect::<Vec<_>>(),
            vec![
                "Solo: claude runs without status reports in this terminal (Solo's files for it are missing). A new terminal fixes it."
            ],
            "{stderr}"
        );
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test waiting for a short shell script"
    )]
    fn bash_wrapper_says_when_hook_settings_cant_be_restored() {
        // Not WSL's bash in System32: it has its own file system.
        let Some(bash) = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| !dir.to_string_lossy().to_lowercase().contains("system32"))
                .map(|dir| dir.join(if cfg!(windows) { "bash.exe" } else { "bash" }))
                .find(|bash| bash.is_file())
        }) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("claude");
        std::fs::write(&fake, "#!/bin/sh\necho \"ARGS: $*\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = dir.path().join("integration.sh");
        std::fs::write(&script, BASH_SCRIPT).unwrap();
        let posix = |path: &Path| {
            let path = path.to_string_lossy().replace('\\', "/");
            match path.split_once(":/") {
                Some((drive, rest)) if cfg!(windows) && drive.len() == 1 => {
                    format!("/{}/{rest}", drive.to_ascii_lowercase())
                }
                _ => path,
            }
        };
        // `sleep` is in bash's own folder (Git Bash's usr/bin).
        let bash_dir = bash.parent().map(posix).unwrap_or_default();
        let output = std::process::Command::new(&bash)
            .env_clear()
            .env("PATH", format!("{}:{bash_dir}:/usr/bin:/bin", posix(&bin)))
            .env(SHELL_NONCE_ENV, "n1")
            .env("SOLO_CLAUDE_SETTINGS", posix(&dir.path().join("gone.json")))
            .args(["--norc", "--noprofile", "-c"])
            .arg(format!(
                "source '{}'; [ \"$(command -v claude)\" = claude ] && claude hi",
                posix(&script)
            ))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stdout.contains("ARGS: ") {
            // This bash can't run the fake (e.g. WSL's bash.exe): nothing to check.
            return;
        }
        assert!(stdout.contains("ARGS: hi"), "{stdout}{stderr}");
        assert!(
            stdout.contains("\x1b]6973;agent;nonce=n1;restore-files\x07"),
            "{stdout:?}"
        );
        assert!(
            stdout.contains("\x1b]6973;agent;nonce=n1;no-hooks;claude\x07"),
            "{stdout:?}"
        );
        assert!(
            stderr.contains("Solo: claude runs without status reports in this terminal"),
            "{stderr}"
        );
    }

    #[test]
    fn prepends_to_path_keeping_its_spelling() {
        let dir = std::path::Path::new(if cfg!(windows) {
            r"C:\Data\bin"
        } else {
            "/data/bin"
        });
        let (first, second) = if cfg!(windows) {
            (r"C:\Windows", r"C:\Tools")
        } else {
            ("/usr/bin", "/bin")
        };
        let separator = if cfg!(windows) { ";" } else { ":" };
        let dir_str = dir.to_str().unwrap();

        let mut env: HashMap<String, String> =
            [("Path".to_string(), [first, dir_str, second].join(separator))]
                .into_iter()
                .collect();
        prepend_to_path(&mut env, dir);
        assert_eq!(env.len(), 1);
        assert_eq!(env["Path"], [dir_str, first, second].join(separator));

        let mut env = HashMap::default();
        prepend_to_path(&mut env, dir);
        assert!(env["PATH"].starts_with(dir_str));
    }

    /// `solo-cli` can be typed in an installed Solo's terminals: its folder
    /// goes last, so its `conpty.dll` and `OpenConsole.exe` don't win over
    /// others, and only once. A packaged Solo's goes first, as before.
    #[test]
    fn puts_solo_clis_folder_on_path() {
        let (dir, first, second, separator) = if cfg!(windows) {
            (r"C:\Program Files\Solo", r"C:\Windows", r"C:\Tools", ";")
        } else {
            ("/opt/solo", "/usr/bin", "/bin", ":")
        };
        let path = [first, second].join(separator);
        let with_path = |key: &str, value: &str| -> HashMap<String, String> {
            [(key.to_string(), value.to_string())].into_iter().collect()
        };

        // Installed (the installer, the zip): last.
        let mut env = with_path("Path", &path);
        add_cli_dir_to_path(&mut env, Path::new(dir), false);
        assert_eq!(env.len(), 1);
        assert_eq!(env["Path"], [first, second, dir].join(separator));
        // A new terminal of a Solo started from a Solo terminal: not twice.
        add_cli_dir_to_path(&mut env, Path::new(dir), false);
        assert_eq!(env["Path"], [first, second, dir].join(separator));

        // Already on PATH, anywhere: left as it is.
        let on_path = [first, dir, second].join(separator);
        let mut env = with_path("PATH", &on_path);
        add_cli_dir_to_path(&mut env, Path::new(dir), false);
        assert_eq!(env["PATH"], on_path);
        if cfg!(windows) {
            for spelling in [r"c:\program files\solo\", "C:/Program Files/Solo"] {
                let on_path = [first, spelling, second].join(separator);
                let mut env = with_path("PATH", &on_path);
                add_cli_dir_to_path(&mut env, Path::new(dir), false);
                assert_eq!(env["PATH"], on_path, "{spelling}");
            }
        }

        // The rest of PATH stays as it is, even with a separator at the end.
        let trailing = format!("{first}{separator}");
        let mut env = with_path("PATH", &trailing);
        add_cli_dir_to_path(&mut env, Path::new(dir), false);
        assert_eq!(env["PATH"], format!("{first}{separator}{dir}"));
        let mut env = with_path("PATH", "");
        add_cli_dir_to_path(&mut env, Path::new(dir), false);
        assert_eq!(env["PATH"], dir);

        // Without PATH in the terminal's environment: Solo's own, then it.
        let mut env = HashMap::default();
        add_cli_dir_to_path(&mut env, Path::new(dir), false);
        assert!(env["PATH"].ends_with(dir), "{}", env["PATH"]);

        // Packaged (the Microsoft Store): first, and moved there if it was
        // on PATH already.
        let mut env = with_path("Path", &[first, dir, second].join(separator));
        add_cli_dir_to_path(&mut env, Path::new(dir), true);
        assert_eq!(env["Path"], [dir, first, second].join(separator));
    }

    /// A fake `CODEX_HOME` and `ProgramData`, so the user's own Codex config
    /// isn't read.
    fn codex_env(home: &Path, program_data: &Path, args: Option<&str>) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = [
            ("CODEX_HOME".to_string(), home.to_string_lossy().into_owned()),
            (
                "ProgramData".to_string(),
                program_data.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        if let Some(args) = args {
            env.insert("SOLO_CODEX_ARGS".to_string(), args.to_string());
        }
        env
    }

    const AGENT_CLI: &str = "You are in a terminal of Solo. With solo-cli agent you can list the agents in the other Solo terminals, send them prompts, wait for them and read their answers. Run solo-cli agent help first to see how.";

    #[test]
    fn codex_is_told_about_solo_cli_as_developer_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex-home");
        let program_data = dir.path().join("program-data");
        let project = dir.path().join("project").join("sub");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        // A config of the user's that has nothing to do with it.
        std::fs::write(home.join("config.toml"), "model = 'gpt-5.5'\n").unwrap();

        // After the hooks and the IDE tools.
        let mut env = codex_env(&home, &program_data, Some("-c\nhooks=x"));
        integrate_codex_agent_cli(AGENT_CLI, Some(&project), &mut env);
        let args: Vec<&str> = env["SOLO_CODEX_ARGS"].split('\n').collect();
        assert_eq!(args.len(), 4, "{args:?}");
        assert_eq!(&args[..2], ["-c", "hooks=x"]);
        assert_eq!(args[2], "-c");
        let (key, value) = args[3].split_once('=').unwrap();
        assert_eq!(key, "developer_instructions");
        // The value is TOML Codex can read, and it's the whole sentence.
        let value: toml::Value = toml::from_str(&format!("v = {value}")).unwrap();
        assert_eq!(value["v"].as_str(), Some(AGENT_CLI));

        // Alone, when nothing else was added for Codex.
        let mut env = codex_env(&home, &program_data, None);
        integrate_codex_agent_cli(AGENT_CLI, None, &mut env);
        assert_eq!(
            env["SOLO_CODEX_ARGS"],
            format!("-c\ndeveloper_instructions='{AGENT_CLI}'")
        );

        // Text TOML can't hold as a literal string isn't passed.
        let mut env = codex_env(&home, &program_data, Some("-c\nhooks=x"));
        integrate_codex_agent_cli("Don't", None, &mut env);
        assert_eq!(env["SOLO_CODEX_ARGS"], "-c\nhooks=x");
    }

    /// Codex takes `-c developer_instructions` over the user's own, so it's
    /// not passed when their config has some, or can't be read as TOML.
    #[test]
    fn codexs_own_developer_instructions_are_kept() {
        let cases: [(&str, &str); 6] = [
            ("codex-home/config.toml", "developer_instructions = 'mine'\n"),
            (
                "codex-home/config.toml",
                "model = 'x'\ndeveloper_instructions = \"\"\"\nmine\n\"\"\"\n[profiles.work]\nmodel = 'y'\n",
            ),
            // Not TOML: what Codex makes of it is unknown.
            ("codex-home/config.toml", "developer_instructions = mine\n"),
            (
                "codex-home/managed_config.toml",
                "developer_instructions = 'the admin s'\n",
            ),
            (
                "program-data/OpenAI/Codex/managed_config.toml",
                "developer_instructions = 'the admin s'\n",
            ),
            ("project/.codex/config.toml", "developer_instructions = 'ours'\n"),
        ];
        for (file, contents) in cases {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("codex-home");
            let program_data = dir.path().join("program-data");
            let project = dir.path().join("project").join("sub");
            std::fs::create_dir_all(&project).unwrap();
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            let mut env = codex_env(&home, &program_data, Some("-c\nhooks=x"));
            integrate_codex_agent_cli(AGENT_CLI, Some(&project), &mut env);
            if cfg!(windows) || !file.starts_with("program-data") {
                assert_eq!(env["SOLO_CODEX_ARGS"], "-c\nhooks=x", "{file}");
            }
            let mut env = codex_env(&home, &program_data, None);
            integrate_codex_agent_cli(AGENT_CLI, Some(&project), &mut env);
            if cfg!(windows) || !file.starts_with("program-data") {
                assert!(!env.contains_key("SOLO_CODEX_ARGS"), "{file}");
            }
        }
    }

    /// Only a top-level `developer_instructions` key is the user's own: the
    /// words in a comment, a string or another table's key aren't.
    #[test]
    fn developer_instructions_elsewhere_in_codexs_config_dont_count() {
        let contents = [
            "# developer_instructions = 'not yet'\nmodel = 'x'\n",
            "notes = 'set developer_instructions later'\n",
            "[profiles.work]\ndeveloper_instructions = 'a profile'\n",
            "my_developer_instructions = 'x'\n",
            "",
        ];
        for contents in contents {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("codex-home");
            let program_data = dir.path().join("program-data");
            let project = dir.path().join("project");
            std::fs::create_dir_all(project.join(".codex")).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("config.toml"), contents).unwrap();
            std::fs::write(project.join(".codex").join("config.toml"), contents).unwrap();
            let mut env = codex_env(&home, &program_data, None);
            integrate_codex_agent_cli(AGENT_CLI, Some(&project), &mut env);
            assert_eq!(
                env.get("SOLO_CODEX_ARGS").map(String::as_str),
                Some(format!("-c\ndeveloper_instructions='{AGENT_CLI}'").as_str()),
                "{contents}"
            );
        }
    }

    /// The PowerShell `codex` wrapper passes the instructions, spaces and
    /// all, as one argument after `-c`.
    #[cfg(windows)]
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test waiting for a short shell script"
    )]
    fn powershell_codex_wrapper_passes_the_instructions_as_one_argument() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            bin.join("codex.ps1"),
            "foreach ($a in $args) { Write-Output (\"ARG: \" + $a) }\n",
        )
        .unwrap();
        let script = dir.path().join("integration.ps1");
        std::fs::write(&script, POWERSHELL_SCRIPT).unwrap();
        let home = dir.path().join("codex-home");
        let mut env = codex_env(&home, &dir.path().join("program-data"), None);
        integrate_codex_agent_cli(AGENT_CLI, None, &mut env);
        let path = format!(
            "{};{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let Ok(output) = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
            ])
            .arg("-Command")
            .arg(format!(
                ". ([scriptblock]::Create([IO.File]::ReadAllText('{}'))); codex exec hi",
                script.display()
            ))
            .envs(env.iter())
            .env("PATH", path)
            .output()
        else {
            return;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let args: Vec<&str> = stdout
            .lines()
            // The integration's escape sequences can come first on a line.
            .filter_map(|line| Some(line.split_once("ARG: ")?.1))
            .collect();
        assert_eq!(
            args,
            [
                "-c",
                &format!("developer_instructions='{AGENT_CLI}'"),
                "exec",
                "hi"
            ],
            "{stdout}"
        );
    }

    #[test]
    fn tracks_a_command_block() {
        let mut integration = ShellIntegration::default();
        integration.handle_mark(
            AlacShellMark::WorkingDirectory("file://host/C:/work%20dir".into()),
            0,
        );
        integration.handle_mark(AlacShellMark::PromptStart, 0);
        integration.handle_mark(AlacShellMark::CommandStart, 0);
        integration.handle_mark(AlacShellMark::CommandExecuted, 1);
        integration.handle_mark(AlacShellMark::CommandFinished { exit_code: Some(2) }, 4);
        integration.handle_mark(AlacShellMark::PromptStart, 5);

        let blocks = integration.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].prompt_line, 0);
        assert_eq!(blocks[0].input_line, Some(0));
        assert_eq!(blocks[0].output_line, Some(1));
        assert_eq!(blocks[0].end_line, Some(4));
        assert_eq!(blocks[0].exit_code, Some(2));
        assert!(!blocks[0].is_running());
        assert_eq!(
            blocks[0].working_directory,
            Some(PathBuf::from("C:\\work dir"))
        );
        assert_eq!(blocks[1].prompt_line, 5);
    }

    #[test]
    fn saves_and_restores_blocks() {
        let mut integration = ShellIntegration::default();
        for (prompt, output, end) in [(0, 1, 3), (4, 5, 6)] {
            integration.handle_mark(AlacShellMark::PromptStart, prompt);
            integration.handle_mark(
                AlacShellMark::CommandLine {
                    command: "ls".into(),
                    nonce: None,
                },
                prompt,
            );
            integration.handle_mark(AlacShellMark::CommandExecuted, output);
            integration.handle_mark(AlacShellMark::CommandFinished { exit_code: Some(0) }, end);
        }
        integration.handle_mark(AlacShellMark::PromptStart, 7);

        let saved = integration.saved_blocks(4..7);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].prompt_line, 0);
        assert_eq!(saved[0].output_line, Some(1));
        assert_eq!(saved[0].end_line, Some(2));
        assert_eq!(saved[0].command.as_deref(), Some("ls"));

        let mut restored = ShellIntegration::default();
        restored.handle_mark(AlacShellMark::PromptStart, 20);
        restored.restore_blocks(&saved, |line| line + 10, 15);
        let blocks = restored.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].prompt_line, 10);
        assert_eq!(blocks[0].end_line, Some(12));
        assert!(!blocks[0].is_running());
        assert_eq!(blocks[1].prompt_line, 20);
    }

    #[test]
    fn parses_unix_file_uri() {
        assert_eq!(
            path_from_file_uri("file://host/home/me"),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(path_from_file_uri("http://host/x"), None);
    }

    /// A working directory on another machine isn't taken from OSC 7: looking
    /// at it would connect there (R3 L-S8).
    #[test]
    fn network_directories_from_osc_7_are_ignored() {
        assert_eq!(path_from_file_uri("file://host//server/share/dir"), None);
        assert_eq!(path_from_file_uri("file://host/%5C%5Cserver%5Cshare"), None);
        assert_eq!(path_from_file_uri("file://host///?/UNC/server/share"), None);
        assert_eq!(
            path_from_file_uri("file://host/C:/Users/me"),
            Some(PathBuf::from(r"C:\Users\me"))
        );
    }

    #[test]
    fn integrates_supported_shells_without_user_args() {
        let env = &mut HashMap::default();
        let shell = integrate_shell(Shell::System, "powershell.exe", true, env);
        assert!(matches!(
            shell,
            Shell::WithArguments { ref args, .. }
                if args[..3] == ["-NoLogo", "-NoExit", "-Command"]
                    && args[3].contains("/powershell-integration-")
                    && !args.iter().any(|arg| arg.contains("Encoded"))
        ));

        let shell = integrate_shell(Shell::Program("bash".into()), "bash", false, env);
        assert!(matches!(shell, Shell::WithArguments { ref args, .. } if args[0] == "--rcfile"));

        let shell = integrate_shell(Shell::Program("/usr/bin/fish".into()), "fish", false, env);
        assert!(
            matches!(shell, Shell::WithArguments { ref args, .. } if args[0] == "--init-command")
        );
        // Only the nonce (and the hook program, when it's next to Solo):
        // these shells take their scripts as arguments.
        assert!(
            env.keys().all(|key| key == SHELL_NONCE_ENV
                || key == AGENT_TOKEN_ENV
                || key == AGENT_HOOK_ENV),
            "{env:?}"
        );

        for unsupported in ["wsl.exe", r"C:\Windows\System32\bash.exe"] {
            let shell = Shell::Program(unsupported.into());
            assert_eq!(
                integrate_shell(shell.clone(), unsupported, true, env),
                shell
            );
        }

        let user_shell = Shell::WithArguments {
            program: "pwsh".into(),
            args: vec!["-NoProfile".into()],
            title_override: None,
        };
        assert_eq!(
            integrate_shell(user_shell.clone(), "pwsh", true, env),
            user_shell
        );
    }

    /// The load command runs the script whatever the execution policy, from a
    /// path with quotes and non-ASCII characters in it.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods, reason = "test")]
    fn powershell_loads_scripts_under_a_restricted_policy() {
        let temp = tempfile::tempdir().unwrap();
        // PowerShell takes curly quotes for single quotes too (R3 L-S2).
        let directory = temp.path().join("it's O’Brien ‘q‛ 终端");
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("script.ps1");
        std::fs::write(
            &script,
            "$global:solo = '已加载'\nWrite-Output \"loaded $global:solo\"\n",
        )
        .unwrap();
        let path = script.to_string_lossy().replace('\\', "/");
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-NonInteractive"])
            .args(["-ExecutionPolicy", "Restricted", "-Command"])
            .arg(format!(
                "{}; if ($global:solo -eq '已加载') {{ 'script-loaded' }}",
                powershell_load_command(&path)
            ))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("script-loaded"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn only_trusts_sequences_with_the_nonce() {
        let shell = |value: &str, nonce: Option<&str>| AlacShellMark::Property {
            key: "Shell".into(),
            value: value.into(),
            nonce: nonce.map(str::to_string),
        };
        let command = |command: &str, nonce: Option<&str>| AlacShellMark::CommandLine {
            command: command.into(),
            nonce: nonce.map(str::to_string),
        };

        let mut integration = ShellIntegration::new(Some("abc123".into()));
        integration.handle_mark(AlacShellMark::PromptStart, 0);
        integration.handle_mark(shell(r"C:\evil.exe", None), 0);
        integration.handle_mark(shell(r"C:\evil.exe", Some("guess")), 0);
        assert_eq!(integration.shell(), None);
        integration.handle_mark(shell("pwsh.exe", Some("abc123")), 0);
        assert_eq!(integration.shell(), Some("pwsh.exe"));
        integration.handle_mark(command("rm -rf ~", None), 1);
        assert_eq!(integration.blocks()[0].command, None);
        integration.handle_mark(command("ls", Some("abc123")), 1);
        assert_eq!(integration.blocks()[0].command.as_deref(), Some("ls"));

        // Without Solo's integration, no shell to run is trusted.
        let mut integration = ShellIntegration::new(None);
        integration.handle_mark(shell("pwsh.exe", Some("abc123")), 0);
        assert_eq!(integration.shell(), None);
    }

    #[test]
    fn integrated_shells_get_a_nonce() {
        let env = &mut HashMap::default();
        integrate_shell(Shell::Program("bash".into()), "bash", false, env);
        let nonce = env.get(SHELL_NONCE_ENV).cloned().unwrap();
        assert_eq!(nonce.len(), 16);
        integrate_shell(Shell::Program("bash".into()), "bash", false, env);
        assert_ne!(env.get(SHELL_NONCE_ENV), Some(&nonce));
    }

    /// SOLO: the report of what Claude Code listed in the background (G87).
    #[test]
    fn parses_background_tasks_reports() {
        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let tasks = AgentBackgroundTasks::parse(&params(&[
            "tasks",
            "17",
            "s1",
            "",
            "3",
            "subagent:completed,shell:running,cloud session:Pending",
        ]))
        .expect("not parsed");
        assert_eq!(tasks.sent_at_ms, Some(17));
        assert_eq!(tasks.raw_session_id.as_deref(), Some("s1"));
        assert_eq!(tasks.count, 3);
        assert_eq!(
            tasks.summary(),
            "subagent:completed,shell:running,cloud session:Pending"
        );
        assert!(tasks.any_in_progress());
        assert!(!tasks.all_wake_with_a_prompt());
        // Only ended ones, whatever their case.
        let ended = AgentBackgroundTasks::parse(&params(&[
            "tasks",
            "1",
            "",
            "",
            "4",
            "subagent:Completed,shell:failed,shell:killed,monitor:stopped",
        ]))
        .unwrap();
        assert!(!ended.any_in_progress());
        // A status not known, or none: going on.
        for listed in ["teammate:paused", "shell:?", "shell", "workflow:"] {
            let tasks =
                AgentBackgroundTasks::parse(&params(&["tasks", "1", "", "", "1", listed])).unwrap();
            assert!(tasks.any_in_progress(), "{listed}");
        }
        // Subagents alone start a turn with a prompt when they wake Claude.
        let subagents = AgentBackgroundTasks::parse(&params(&[
            "tasks",
            "1",
            "",
            "",
            "2",
            "subagent:running,shell:completed",
        ]))
        .unwrap();
        assert!(subagents.all_wake_with_a_prompt());
        // More than were listed: those not listed may go on, and may be
        // anything.
        let many =
            AgentBackgroundTasks::parse(&params(&["tasks", "1", "", "", "25", "subagent:completed"]))
                .unwrap();
        assert!(many.any_in_progress());
        assert!(!many.all_wake_with_a_prompt());
        assert_eq!(many.summary(), "subagent:completed (+24)");
        // Not a tasks report, or without a count.
        assert_eq!(
            AgentBackgroundTasks::parse(&params(&["wait", "1", "", "", "1", "shell:running"])),
            None
        );
        assert_eq!(AgentBackgroundTasks::parse(&params(&["tasks", "1"])), None);
        assert_eq!(
            AgentBackgroundTasks::parse(&params(&["tasks", "1", "", "", "x", "shell:running"])),
            None
        );
        // An older Solo takes it for no report at all.
        assert_eq!(AgentHook::parse(&params(&["tasks", "1", "", "", "1", "shell:running"])), None);

        // It explains the wait or stop with the same order and session only.
        let wait = AgentHook::parse(&params(&["wait", "17", "s1"])).unwrap();
        assert_eq!(
            wait.clone().explained_by(Some(tasks.clone())).background_tasks,
            Some(tasks.clone())
        );
        let other = AgentHook::parse(&params(&["wait", "18", "s1"])).unwrap();
        assert_eq!(other.explained_by(Some(tasks.clone())).background_tasks, None);
        let prompt = AgentHook::parse(&params(&["prompt", "17", "s1"])).unwrap();
        assert_eq!(prompt.explained_by(Some(tasks)).background_tasks, None);
        // The older format: a wait alone.
        assert_eq!(wait.explained_by(None).background_tasks, None);
    }

    /// SOLO: the hook program and Solo agree on which statuses have ended.
    #[test]
    fn hook_program_ends_the_same_task_statuses() {
        let program = include_str!("../../solo_agent_hook/src/main.rs");
        let header = format!(
            "const ENDED_TASK_STATUSES: [&str; {}] = [",
            ENDED_TASK_STATUSES.len()
        );
        let list = program
            .split_once(&header)
            .and_then(|(_, rest)| rest.split_once("];"))
            .map(|(list, _)| list)
            .expect("the hook program has no list of the same length");
        for status in ENDED_TASK_STATUSES {
            assert!(
                list.contains(&format!("\"{status}\",")),
                "the hook program doesn't end {status}"
            );
        }
    }

    #[test]
    fn parses_agent_hooks() {
        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        assert_eq!(
            AgentHook::parse(&params(&["prompt", "1793624689993"])),
            Some(AgentHook {
                kind: AgentHookKind::PromptSubmitted,
                sent_at_ms: Some(1793624689993),
                session_id: None,
                raw_session_id: None,
                agent: None,
                working_directory: None,
                background_tasks: None,
            })
        );
        // `date` without %N leaves the time out.
        assert_eq!(
            AgentHook::parse(&params(&["stop", ""])),
            Some(AgentHook {
                kind: AgentHookKind::Stopped,
                sent_at_ms: None,
                session_id: None,
                raw_session_id: None,
                agent: None,
                working_directory: None,
                background_tasks: None,
            })
        );
        // The session id, added at the end.
        let session_id = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let hook = AgentHook::parse(&params(&["start", "1793624689993", session_id])).unwrap();
        assert_eq!(hook.session_id.unwrap().to_string(), session_id);
        assert_eq!(
            AgentHook::parse(&params(&["start", "1", "not-a-uuid"]))
                .and_then(|hook| hook.session_id),
            None
        );
        assert_eq!(
            AgentSessionId::parse("00000000-0000-0000-0000-00000000000a")
                .unwrap()
                .to_string(),
            "00000000-0000-0000-0000-00000000000a"
        );
        // SOLO: hex digits only (G88).
        for bad in [
            "+f6ed4b2-755b-4e18-8bd1-f60252548036",
            "0f6ed4b2-+55b-4e18-8bd1-f60252548036",
            "0f6ed4b2-755b-4e18-8bd1-f6025254803g",
        ] {
            assert_eq!(AgentSessionId::parse(bad), None, "{bad}");
        }
        // SOLO: a session the agent resumed (G88), which isn't another hook.
        let resumed = params(&["resumed", "1", session_id, "codex"]);
        assert_eq!(parse_agent_resumed(&resumed).as_deref(), Some(session_id));
        assert_eq!(AgentHook::parse(&resumed), None);
        assert_eq!(parse_agent_resumed(&params(&["start", "1", session_id])), None);
        assert_eq!(parse_agent_resumed(&params(&["resumed", "1", "a;b"])), None);
        assert_eq!(parse_agent_resumed(&params(&["resumed", "1"])), None);
        assert_eq!(
            AgentHook::parse(&params(&["input"])).map(|hook| hook.kind),
            Some(AgentHookKind::NeedsInput)
        );
        assert_eq!(AgentHook::parse(&params(&["dance", "1"])), None);
        // The public protocol: states by name, a sequence number, an agent's
        // name for programs Solo doesn't know.
        let hook = AgentHook::parse(&params(&["working", "3", "", "my agent"])).unwrap();
        assert_eq!(hook.kind, AgentHookKind::PromptSubmitted);
        assert_eq!(hook.sent_at_ms, Some(3));
        assert_eq!(hook.session_id, None);
        assert_eq!(hook.agent.as_deref(), Some("my agent"));
        assert_eq!(
            AgentHook::parse(&params(&["blocked"])).map(|hook| hook.kind),
            Some(AgentHookKind::NeedsInput)
        );
        for name in ["", "a\u{7}b", "evil;x", &"x".repeat(41)] {
            assert_eq!(
                AgentHook::parse(&params(&["idle", "1", "", name])).and_then(|hook| hook.agent),
                None,
                "{name:?}"
            );
        }
        assert_eq!(AgentHook::parse(&[]), None);

        // Where the agent works, percent-encoded, after the agent's name.
        let hook = AgentHook::parse(&params(&[
            "prompt",
            "1",
            "",
            "",
            r"C:%5CGit%5C%E9%BE%99%3Bx",
        ]))
        .unwrap();
        assert_eq!(hook.agent, None);
        assert_eq!(
            hook.working_directory,
            Some(PathBuf::from("C:\\Git\\\u{9f99};x"))
        );
        // Split at a `;` the encoding missed: joined back.
        let hook =
            AgentHook::parse(&params(&["prompt", "1", "", "codex", r"C:%5Ca", "b"])).unwrap();
        assert_eq!(hook.working_directory, Some(PathBuf::from("C:\\a;b")));
        // Not a path, or not valid: none.
        for bad in ["relative", "%ZZ", "%C3", "C:%5C%07"] {
            assert_eq!(
                AgentHook::parse(&params(&["prompt", "1", "", "", bad]))
                    .unwrap()
                    .working_directory,
                None,
                "{bad}"
            );
        }
        for kind in AgentHookKind::ALL {
            assert_eq!(
                AgentHook::parse(&params(&[kind.as_str()])).map(|hook| hook.kind),
                Some(kind)
            );
        }
    }

    #[test]
    fn agent_reports_need_the_nonce() {
        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let integration = ShellIntegration::new(Some("abc123".to_string()));
        let report = params(&["nonce=abc123", "prompt", "1"]);
        assert_eq!(
            integration.authenticate_agent_report(&report),
            Some(&report[1..])
        );
        for bad in [
            &["prompt", "1"][..],
            &["nonce=abc124", "prompt"][..],
            &["nonce=", "prompt"][..],
            &["abc123", "prompt"][..],
            &[][..],
        ] {
            assert_eq!(
                integration.authenticate_agent_report(&params(bad)),
                None,
                "{bad:?}"
            );
        }
        // A terminal Solo didn't give a nonce trusts no report.
        assert_eq!(
            ShellIntegration::new(None).authenticate_agent_report(&params(&["nonce=", "prompt"])),
            None
        );
    }

    // SOLO: the integration scripts take the nonce out of the environment, so
    // hooks (run by agents run in the shell) report with the agent key, which
    // the shell's programs do have.
    #[test]
    fn hooks_report_with_the_agent_key() {
        let mut env = HashMap::default();
        integrate_shell(
            Shell::Program("powershell.exe".into()),
            "powershell.exe",
            true,
            &mut env,
        );
        let nonce = env.get(SHELL_NONCE_ENV).cloned().unwrap();
        let token = env.get(AGENT_TOKEN_ENV).cloned().unwrap();
        assert_ne!(token, nonce);
        assert_eq!(token, agent_token(&nonce));
        // The key can't stand in for the nonce in prompt marks.
        assert_ne!(agent_token(&token), nonce);

        let integration = ShellIntegration::new(Some(nonce));
        let report: Vec<String> = [format!("nonce={token}"), "prompt".into()].into();
        assert_eq!(
            integration.authenticate_agent_report(&report),
            Some(&report[1..])
        );
        let other: Vec<String> = [
            format!("nonce={}", agent_token("another terminal")),
            "prompt".into(),
        ]
        .into();
        assert_eq!(integration.authenticate_agent_report(&other), None);
    }

    #[test]
    fn network_paths_are_no_working_directories() {
        for network in [
            r"\\attacker\share",
            "//attacker/share",
            r"/\attacker\share",
            r"\/attacker/share",
            r"\\?\UNC\attacker\share",
            r"\\.\pipe\x",
        ] {
            assert!(is_network_path(Path::new(network)), "{network}");
        }
        for local in [r"C:\work", r"\\?\C:\work", "/home/me", "relative"] {
            assert!(!is_network_path(Path::new(local)), "{local}");
        }
        let hook = AgentHook::parse(&[
            "prompt".to_string(),
            "1".to_string(),
            String::new(),
            String::new(),
            r"%5C%5Cattacker%5Cshare".to_string(),
        ])
        .unwrap();
        assert_eq!(hook.working_directory, None);
    }

    #[test]
    fn copilot_hooks_report_each_event() {
        let hooks = copilot_hooks(r"C:\Program Files\it's\solo-agent-hook.exe");
        let command = |event: &str, shell: &str| {
            hooks["hooks"][event][0]["hooks"][0][shell]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            command("UserPromptSubmit", "powershell"),
            r"& 'C:\Program Files\it''s\solo-agent-hook.exe' prompt --agent copilot"
        );
        assert_eq!(
            command("Stop", "bash"),
            r"'C:\Program Files\it'\''s\solo-agent-hook.exe' stop --agent copilot"
        );
        assert_eq!(
            command("PermissionRequest", "powershell"),
            r"& 'C:\Program Files\it''s\solo-agent-hook.exe' input --agent copilot"
        );
        assert_eq!(
            command("SessionStart", "bash"),
            r"'C:\Program Files\it'\''s\solo-agent-hook.exe' start --agent copilot"
        );
    }

    #[test]
    fn opencode_cli_config_keeps_the_users_plugins() {
        let plugin =
            "file:///C:/Users/me/AppData/Local/Temp/solo-shell-integration/opencode-plugin";
        let parse = |config: Option<String>| -> serde_json::Value {
            serde_json::from_str(&config.expect("a config")).expect("JSON")
        };
        let solo = serde_json::json!({ "package": plugin });
        assert_eq!(
            parse(opencode_cli_config(plugin, None)),
            serde_json::json!({ "plugins": [solo] })
        );
        assert_eq!(
            parse(opencode_cli_config(
                plugin,
                Some((
                    r#"{"theme":{"name":"x"}}"#,
                    Path::new("/home/me/.config/opencode")
                ))
            )),
            serde_json::json!({ "plugins": [solo] })
        );
        // Their list, in order, with relative paths made absolute, then Solo's.
        let dir = Path::new("/home/me/.config/opencode");
        let user = r#"{"plugins": ["-opencode.notifications", "./plugins/status",
            {"package": "../shared", "options": {"compact": true}}, "@acme/tui@1.0.0"]}"#;
        assert_eq!(
            parse(opencode_cli_config(plugin, Some((user, dir)))),
            serde_json::json!({ "plugins": [
                "-opencode.notifications",
                dir.join("./plugins/status").to_string_lossy(),
                { "package": dir.join("../shared").to_string_lossy(), "options": { "compact": true } },
                "@acme/tui@1.0.0",
                solo,
            ] })
        );
        // Their plugins can't be kept: Solo's isn't added.
        assert_eq!(
            opencode_cli_config(plugin, Some(("{ // comment", dir))),
            None
        );
    }

    /// Plugins with different hook programs (Solos side by side) go to
    /// different folders, named by their contents (R3 L-S5).
    #[test]
    fn copilot_plugins_are_named_by_their_contents() {
        let first = write_copilot_plugin("/solo-a/solo-agent-hook", false).unwrap();
        let second = write_copilot_plugin("/solo-b/solo-agent-hook", false).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            write_copilot_plugin("/solo-a/solo-agent-hook", false).unwrap(),
            first
        );
        let hooks = |dir: &str| {
            std::fs::read_to_string(Path::new(dir).join("hooks").join("hooks.json")).unwrap()
        };
        assert!(hooks(&first).contains("/solo-a/"));
        assert!(hooks(&second).contains("/solo-b/"));
        assert_ne!(contents_hash(&["ab", "c"]), contents_hash(&["a", "bc"]));
    }

    #[test]
    fn opencode_plugins_are_written() {
        let (plugin, config_dir) = write_opencode_plugins().expect("writes the plugins");
        let plugin_dir = url::Url::parse(&plugin)
            .expect("a URL")
            .to_file_path()
            .expect("a file URL");
        assert_eq!(
            std::fs::read_to_string(plugin_dir.join("tui.js")).unwrap(),
            OPENCODE_TUI_PLUGIN
        );
        let v1 = Path::new(&config_dir).join("plugins").join("solo.js");
        assert_eq!(std::fs::read_to_string(&v1).unwrap(), OPENCODE_V1_PLUGIN);
        // What the OpenCode 1 plugin imports.
        let import = "../../opencode-plugin/solo-opencode.js";
        assert!(OPENCODE_V1_PLUGIN.contains(import));
        let shared = v1.parent().unwrap().join(import);
        assert_eq!(std::fs::read_to_string(shared).unwrap(), OPENCODE_SHARED);
        assert!(OPENCODE_TUI_PLUGIN.contains("\"./solo-opencode.js\""));
    }

    #[test]
    fn parses_response_reports() {
        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let response = AgentResponse::parse(&params(&[
            "response",
            "1793624689993",
            "ses_4f2a1cB9",
            "opencode",
            "first_token_ms=812,output_tokens=640, generation_ms=5120,effort=High,future=1",
        ]))
        .unwrap();
        assert_eq!(
            response,
            AgentResponse {
                raw_session_id: Some("ses_4f2a1cB9".to_string()),
                first_token_ms: Some(812),
                output_tokens: Some(640),
                generation_ms: Some(5120),
                effort: Some("high".to_string()),
            }
        );
        // Only what's measured; nothing that's no number or no effort.
        let partial = AgentResponse::parse(&params(&[
            "response",
            "",
            "x;y",
            "",
            "first_token_ms=-1,output_tokens=12,effort=a b",
        ]));
        assert_eq!(partial, None);
        let partial =
            AgentResponse::parse(&params(&["response", "", "", "", "effort=low"])).unwrap();
        assert_eq!(partial.effort.as_deref(), Some("low"));
        assert_eq!(partial.raw_session_id, None);
        assert_eq!(AgentResponse::parse(&params(&["response", "1"])), None);
        // Other reports aren't responses, nor responses hooks.
        assert_eq!(
            AgentResponse::parse(&params(&["prompt", "1", "", "x"])),
            None
        );
        assert_eq!(AgentHook::parse(&params(&["response", "1", "", "x"])), None);
    }

    #[test]
    fn copilot_telemetry_goes_to_a_file_per_terminal() {
        let path = copilot_telemetry_file("a1b2c3d4").unwrap();
        assert!(path.ends_with("copilot-otel/a1b2c3d4.jsonl"), "{path:?}");
        assert_eq!(copilot_telemetry_file(""), None);
        assert_eq!(copilot_telemetry_file("../x"), None);
        // Not over telemetry the user set up.
        let mut env = HashMap::default();
        env.insert(
            "COPILOT_OTEL_EXPORTER_TYPE".to_string(),
            "otlp-http".to_string(),
        );
        assert!(copilot_has_own_telemetry(&env));
    }

    #[test]
    fn opencode_session_ids_are_kept_raw() {
        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let hook = AgentHook::parse(&params(&["prompt", "1", "ses_4f2a1cB9", "opencode"])).unwrap();
        assert_eq!(hook.raw_session_id.as_deref(), Some("ses_4f2a1cB9"));
        assert_eq!(hook.session_id, None);
        assert_eq!(hook.agent.as_deref(), Some("opencode"));
        let uuid = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let hook = AgentHook::parse(&params(&["start", "1", uuid])).unwrap();
        assert_eq!(hook.raw_session_id.as_deref(), Some(uuid));
        assert!(hook.session_id.is_some());
        let too_long = "x".repeat(129);
        for bad in ["a b", "a/b", "", too_long.as_str()] {
            assert_eq!(
                AgentHook::parse(&params(&["stop", "1", bad]))
                    .unwrap()
                    .raw_session_id,
                None,
                "{bad:?}"
            );
        }
    }

    /// SOLO: Codex's log events come every 200 ms, unless chosen otherwise.
    #[test]
    fn codex_log_batches_are_short() {
        let mut env = HashMap::default();
        shorten_codex_log_batches(&mut env, |_| None);
        assert_eq!(env["OTEL_BLRP_SCHEDULE_DELAY"], "200");
        let mut env = HashMap::default();
        env.insert("OTEL_BLRP_SCHEDULE_DELAY".to_string(), "5000".to_string());
        shorten_codex_log_batches(&mut env, |_| None);
        assert_eq!(env["OTEL_BLRP_SCHEDULE_DELAY"], "5000");
        let mut env = HashMap::default();
        shorten_codex_log_batches(&mut env, |_| Some("50".to_string()));
        assert!(env.is_empty());
    }

    #[test]
    fn codex_hook_args_are_valid_toml() {
        let cases = [
            (
                false,
                "/opt/solo/solo-agent-hook",
                r#""$SOLO_AGENT_HOOK" --agent codex"#,
            ),
            // Runs in both PowerShell and cmd as is.
            (
                true,
                r"C:\Users\Admin\AppData\Local\Programs\Solo\solo-agent-hook.exe",
                r"C:\Users\Admin\AppData\Local\Programs\Solo\solo-agent-hook.exe --agent codex",
            ),
            // A packaged Solo's execution alias.
            (
                true,
                r"C:\Users\Admin\AppData\Local\Microsoft\WindowsApps\lucas9801.SoloCode_abc123xyz0p4e\solo-agent-hook.exe",
                r"C:\Users\Admin\AppData\Local\Microsoft\WindowsApps\lucas9801.SoloCode_abc123xyz0p4e\solo-agent-hook.exe --agent codex",
            ),
            (
                true,
                r"D:\工具\Solo_2.2-dev\solo-agent-hook.exe",
                r"D:\工具\Solo_2.2-dev\solo-agent-hook.exe --agent codex",
            ),
            (
                true,
                r"C:\Program Files\Solo 测试\solo-agent-hook.exe",
                r"& 'C:\Program Files\Solo 测试\solo-agent-hook.exe' --agent codex",
            ),
            (
                true,
                r"C:\Users\O'Brien\Solo\solo-agent-hook.exe",
                r"& 'C:\Users\O''Brien\Solo\solo-agent-hook.exe' --agent codex",
            ),
            (
                true,
                "C:\\Users\\\u{2019}x\\100% $(x) & y\\solo-agent-hook.exe",
                "& 'C:\\Users\\\u{2019}\u{2019}x\\100% $(x) & y\\solo-agent-hook.exe' --agent codex",
            ),
        ];
        for (is_windows, hook, expected) in cases {
            let args = codex_hook_args(is_windows, hook, false).unwrap();
            assert_eq!(args.len(), 2 * CODEX_HOOK_EVENTS.len());
            for (pair, event) in args.chunks(2).zip(CODEX_HOOK_EVENTS) {
                assert_eq!(pair[0], "-c");
                let (key, value) = pair[1].split_once('=').unwrap();
                assert_eq!(key, format!("hooks.{event}"));
                // What Codex does with a `-c` value.
                let parsed: toml::Table = toml::from_str(&format!("value = {value}")).unwrap();
                let hook = &parsed["value"][0]["hooks"][0];
                assert_eq!(hook["type"].as_str(), Some("command"));
                let timeout = if event == "Interrupt" { 3 } else { 10 };
                assert_eq!(hook["timeout"].as_integer(), Some(timeout));
                assert_eq!(hook["command"].as_str(), Some(expected));
                // Windows PowerShell drops double quotes from arguments, and
                // cmd.exe (running a codex.cmd) expands `%VAR%`.
                assert_eq!(pair[1].contains('"'), !is_windows, "{}", pair[1]);
                if is_windows {
                    assert!(!expected.contains("%SOLO"), "{expected}");
                }
            }
        }
        // A path TOML can't hold in a literal string.
        assert_eq!(
            codex_hook_args(true, r"C:\a''b\solo-agent-hook.exe", false),
            None
        );
        // A short (8.3) path, which `cmd /C` runs too (R3 L-S4).
        let args = codex_hook_args(true, r"C:\PROGRA~1\Solo\SOLO-A~1.EXE", false).unwrap();
        assert!(
            args[1].contains(r"command='C:\PROGRA~1\Solo\SOLO-A~1.EXE --agent codex'"),
            "{}",
            args[1]
        );
    }

    /// SOLO: With `codex_edit_hooks`, Codex also gets a `PostToolUse` hook
    /// that only its `apply_patch` runs, with the same command (R3 M5).
    #[test]
    fn codex_edit_hook_is_for_apply_patch_only() {
        for (is_windows, hook) in [
            (false, "/opt/solo/solo-agent-hook"),
            (true, r"C:\Solo\solo-agent-hook.exe"),
            (true, r"C:\Program Files\Solo\solo-agent-hook.exe"),
        ] {
            let without = codex_hook_args(is_windows, hook, false).unwrap();
            assert!(!without.iter().any(|arg| arg.contains("PostToolUse")));
            let with = codex_hook_args(is_windows, hook, true).unwrap();
            assert_eq!(with[..without.len()], without[..]);
            assert_eq!(with.len(), without.len() + 2);
            assert_eq!(with[with.len() - 2], "-c");
            let (key, value) = with[with.len() - 1].split_once('=').unwrap();
            assert_eq!(key, "hooks.PostToolUse");
            let parsed: toml::Table = toml::from_str(&format!("value = {value}")).unwrap();
            let group = &parsed["value"][0];
            assert_eq!(group["matcher"].as_str(), Some("apply_patch"));
            let edit_hook = &group["hooks"][0];
            assert_eq!(edit_hook["type"].as_str(), Some("command"));
            assert_eq!(edit_hook["timeout"].as_integer(), Some(10));
            // The same command as the status hooks', which Codex was asked
            // to trust.
            let (_, stop) = without[2 * 3 + 1].split_once('=').unwrap();
            let stop: toml::Table = toml::from_str(&format!("value = {stop}")).unwrap();
            assert_eq!(
                edit_hook["command"],
                stop["value"][0]["hooks"][0]["command"]
            );
        }
    }

    /// A hook path with spaces or parentheses goes to Codex in its short
    /// form, which `cmd /C` runs too, where the volume has short names
    /// (R3 L-S4).
    #[cfg(windows)]
    #[test]
    fn windows_hook_paths_for_any_shell() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Solo Code (x86)");
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("solo-agent-hook.exe");
        std::fs::write(&hook, "").unwrap();
        let path = path_for_any_windows_shell(&hook);
        if path != hook.to_string_lossy() {
            assert!(is_bare_windows_path(&path), "{path}");
            assert_eq!(
                std::fs::canonicalize(&path).unwrap(),
                std::fs::canonicalize(&hook).unwrap()
            );
        }
        let bare = Path::new(r"C:\Solo\solo-agent-hook.exe");
        assert_eq!(
            path_for_any_windows_shell(bare),
            r"C:\Solo\solo-agent-hook.exe"
        );
    }

    /// SOLO: Claude reports the files it edits (R3 M5).
    #[test]
    fn claude_code_reports_the_files_it_edits() {
        let settings = claude_code_settings(&ClaudeHook::Executable(
            r"C:\Solo\solo-agent-hook.exe".into(),
        ));
        let group = &settings["hooks"]["PostToolUse"][0];
        assert_eq!(group["matcher"], "Edit|Write|MultiEdit|NotebookEdit");
        assert_eq!(group["hooks"][0]["args"], serde_json::json!(["edit"]));
        // Before the turn's `Stop`.
        assert!(group["hooks"][0].get("async").is_none());
        // SOLO: and the file is kept as it was before each edit, which the
        // edit waits for.
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["matcher"], "AskUserQuestion|ExitPlanMode");
        assert_eq!(pre[1]["matcher"], "Edit|Write|MultiEdit|NotebookEdit");
        assert_eq!(pre[1]["hooks"][0]["args"], serde_json::json!(["record"]));
        assert!(pre[1]["hooks"][0].get("async").is_none());
        // The scripts can't read the file from the input.
        let settings = claude_code_settings(&ClaudeHook::Sh("/tmp/claude-hook.sh".into()));
        assert!(settings["hooks"].get("PostToolUse").is_none());

        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let path = if cfg!(windows) {
            r"C:\repo\a;b.rs"
        } else {
            "/repo/a;b.rs"
        };
        let encoded = path.replace(';', "%3B");
        assert_eq!(
            parse_agent_edit(&params(&["edit", "1", "s", "", &encoded])),
            Some(PathBuf::from(path))
        );
        // Not an edit, relative, or on the network.
        assert_eq!(
            parse_agent_edit(&params(&["prompt", "1", "s", "", &encoded])),
            None
        );
        assert_eq!(
            parse_agent_edit(&params(&["edit", "1", "s", "", "a.rs"])),
            None
        );
        assert_eq!(
            parse_agent_edit(&params(&["edit", "1", "s", "", r"\\host\share\a.rs"])),
            None
        );
    }

    /// SOLO: a context report names its session; its fields are checked.
    #[test]
    fn parses_agent_context_reports() {
        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let session = "0b6f2c1e-8a8e-4c1a-9a51-3c3f2a0d9e11";
        let fields = "model=claude-opus-5-6,context_window_size=1000000";
        let context = agent_sessions::ContextReport::parse(fields);
        assert_ne!(context, Default::default());
        assert_eq!(
            AgentContextReport::parse(&params(&["context", "17", session, "", fields])),
            Some(AgentContextReport {
                sent_at_ms: Some(17),
                raw_session_id: session.to_string(),
                context,
            })
        );
        // Nothing set: still a report, as something may have been before.
        assert_eq!(
            AgentContextReport::parse(&params(&["context", "", session, "", ""])),
            Some(AgentContextReport {
                sent_at_ms: None,
                raw_session_id: session.to_string(),
                context: Default::default(),
            })
        );
        for report in [
            &["context"][..],
            &["context", "17", session, ""],
            &["context", "17", "", "", fields],
            &["context", "17", "a b", "", fields],
            &["model", "17", session, "", fields],
        ] {
            assert_eq!(
                AgentContextReport::parse(&params(report)),
                None,
                "{report:?}"
            );
        }
    }

    /// SOLO: Claude reports the model it switches to, in the background
    /// (G89).
    #[test]
    fn claude_code_reports_the_model_it_switches_to() {
        let settings = claude_code_settings(&ClaudeHook::Executable(
            r"C:\Solo\solo-agent-hook.exe".into(),
        ));
        let groups = settings["hooks"]["PostModelSwitch"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        // Every switch, whatever the model.
        assert!(groups[0].get("matcher").is_none());
        let hook = &groups[0]["hooks"][0];
        assert_eq!(hook["command"], r"C:\Solo\solo-agent-hook.exe");
        assert_eq!(hook["args"], serde_json::json!(["model"]));
        assert_eq!(hook["async"], true);
        // The scripts can't read the model from the input.
        for hook in [
            ClaudeHook::Sh("/tmp/claude-hook.sh".into()),
            ClaudeHook::PowerShell("C:/temp/claude-hook.ps1".into()),
        ] {
            assert!(claude_code_settings(&hook)["hooks"].get("PostModelSwitch").is_none());
        }

        let params = |params: &[&str]| -> Vec<String> {
            params.iter().map(|param| param.to_string()).collect()
        };
        let session = "0b6f2c1e-8a8e-4c1a-9a51-3c3f2a0d9e11";
        assert_eq!(
            AgentModelSwitch::parse(&params(&[
                "model",
                "1793624689993",
                session,
                "",
                "claude-opus-5-6"
            ])),
            Some(AgentModelSwitch {
                sent_at_ms: Some(1793624689993),
                session_id: AgentSessionId::parse(session),
                raw_session_id: Some(session.to_string()),
                model: "claude-opus-5-6".to_string(),
            })
        );
        assert_eq!(
            AgentModelSwitch::parse(&params(&["model", "", "", "", "claude-sonnet-4-5[1m]"]))
                .map(|switch| (switch.sent_at_ms, switch.session_id, switch.model)),
            Some((None, None, "claude-sonnet-4-5[1m]".to_string()))
        );
        assert_eq!(
            AgentModelSwitch::parse(&params(&[
                "model",
                "1",
                "",
                "",
                "us.anthropic.claude-opus-4-1-20250805-v1:0"
            ]))
            .map(|switch| switch.model),
            Some("us.anthropic.claude-opus-4-1-20250805-v1:0".to_string())
        );
        // No model, one that isn't an id, or not a model report.
        for report in [
            &["model", "1", session, ""][..],
            &["model", "1", session, "", ""][..],
            &["model", "1", session, "", "claude opus"][..],
            &["model", "1", session, "", "a", "b"][..],
            &["model", "1", session, "", "claude-\u{1b}]0;x"][..],
            &["prompt", "1", session, "", "claude-opus-5-6"][..],
        ] {
            assert_eq!(AgentModelSwitch::parse(&params(report)), None, "{report:?}");
        }
        // And it isn't taken for what the agent is doing.
        assert_eq!(
            AgentHook::parse(&params(&["model", "1", session, "", "claude-opus-5-6"])),
            None
        );
    }

    #[test]
    fn claude_code_settings_run_the_hook_for_each_event() {
        let settings =
            claude_code_settings(&ClaudeHook::PowerShell("C:/temp/claude-hook.ps1".into()));
        let hooks = &settings["hooks"];
        let kinds = |event: &str| -> Vec<(Option<String>, String)> {
            hooks[event]
                .as_array()
                .into_iter()
                .flatten()
                .map(|group| {
                    let hook = &group["hooks"][0];
                    assert_eq!(hook["command"], "powershell.exe");
                    assert_eq!(hook["async"], true);
                    let args: Vec<&str> = hook["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|arg| arg.as_str())
                        .collect();
                    assert_eq!(args[args.len() - 2], "C:/temp/claude-hook.ps1");
                    (
                        group["matcher"].as_str().map(str::to_string),
                        args[args.len() - 1].to_string(),
                    )
                })
                .collect()
        };
        assert_eq!(kinds("SessionStart"), vec![(None, "start".to_string())]);
        assert_eq!(
            kinds("UserPromptSubmit"),
            vec![(None, "prompt".to_string())]
        );
        assert_eq!(
            kinds("PermissionRequest"),
            vec![(None, "input".to_string())]
        );
        assert_eq!(kinds("Stop"), vec![(None, "stop".to_string())]);
        assert_eq!(
            kinds("Notification"),
            vec![
                (
                    Some("permission_prompt|elicitation_dialog|agent_needs_input".to_string()),
                    "input".to_string()
                ),
                (Some("idle_prompt".to_string()), "idle".to_string()),
            ]
        );

        let settings = claude_code_settings(&ClaudeHook::Executable(
            r"C:\Solo\solo-agent-hook.exe".into(),
        ));
        let hook = &settings["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(hook["command"], r"C:\Solo\solo-agent-hook.exe");
        assert_eq!(hook["args"], serde_json::json!(["stop"]));

        let settings = claude_code_settings(&ClaudeHook::Sh("/tmp/claude-hook.sh".into()));
        let hook = &settings["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(hook["command"], "sh");
        assert_eq!(
            hook["args"],
            serde_json::json!(["/tmp/claude-hook.sh", "stop"])
        );

        let mut env = HashMap::default();
        integrate_claude_code(cfg!(windows), false, &mut env);
        let written = std::fs::read_to_string(&env["SOLO_CLAUDE_SETTINGS"]).unwrap();
        let written: serde_json::Value = serde_json::from_str(&written).unwrap();
        let args = written["hooks"]["Stop"][0]["hooks"][0]["args"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        // The test binary has no hook program next to it: a script runs.
        let hook_path = args[args.len() - 2].as_str().unwrap_or_default();
        assert!(Path::new(hook_path).is_file());
    }

    #[test]
    fn integrates_zsh_through_zdotdir() {
        let mut env =
            HashMap::from_iter([("ZDOTDIR".to_string(), "/home/me/.config/zsh".to_string())]);
        let shell = Shell::Program("zsh".into());
        assert_eq!(
            integrate_shell(shell.clone(), "zsh", false, &mut env),
            shell
        );
        assert_eq!(env["SOLO_USER_ZDOTDIR"], "/home/me/.config/zsh");
        let zdotdir = PathBuf::from(&env["ZDOTDIR"]);
        assert!(zdotdir.join(".zshrc").is_file());
        assert!(PathBuf::from(&env["SOLO_ZSH_INTEGRATION"]).is_file());
    }

    #[test]
    fn test_claude_code_settings_file_differs_by_hook() {
        let one = claude_code_settings_file_name("{\"hook\":\"C:\\A\\solo-agent-hook.exe\"}");
        let other = claude_code_settings_file_name("{\"hook\":\"C:\\B\\solo-agent-hook.exe\"}");
        assert_ne!(one, other);
        assert_eq!(
            one,
            claude_code_settings_file_name("{\"hook\":\"C:\\A\\solo-agent-hook.exe\"}")
        );
        assert!(one.starts_with("claude-settings-") && one.ends_with(".json"));
    }
}
