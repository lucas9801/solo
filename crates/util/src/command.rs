use std::ffi::OsStr;
#[cfg(not(target_os = "macos"))]
use std::path::Path;

#[cfg(target_os = "macos")]
mod darwin;

#[cfg(target_os = "macos")]
pub use darwin::{Child, Command, Stdio};

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod start_observer;

#[cfg(all(not(target_os = "macos"), any(test, feature = "test-support")))]
use start_observer::ProcessStart;
#[cfg(any(test, feature = "test-support"))]
pub use start_observer::ProcessStarts;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000_u32;

pub use gpui_util::new_std_command;

pub fn new_command(program: impl AsRef<OsStr>) -> Command {
    Command::new(program)
}

/// Like [`Command::spawn`], for callers on the UI thread.
///
/// SOLO: starting a process can take hundreds of milliseconds, for one because
/// the virus scanner reads the program first. So this starts it on a thread
/// for blocking work. When the caller stops waiting for it, the process is
/// dropped as if `spawn` had returned it, so `kill_on_drop` decides what happens
/// to it.
///
/// That thread ends when there is nothing left to do, and on Linux a program can
/// ask to be ended along with the thread that started it. Start programs that
/// keep running on GPUI's background threads instead.
pub async fn spawn_in_background(mut command: Command) -> std::io::Result<Child> {
    smol::unblock(move || command.spawn()).await
}

/// Like [`Command::output`], for callers on the UI thread. See
/// [`spawn_in_background`].
pub async fn output_in_background(mut command: Command) -> std::io::Result<std::process::Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn_in_background(command).await?.output().await
}

#[cfg(not(target_os = "macos"))]
pub type Child = smol::process::Child;

#[cfg(not(target_os = "macos"))]
pub use std::process::Stdio;

#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub struct Command(smol::process::Command);

#[cfg(not(target_os = "macos"))]
impl Command {
    #[inline]
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        #[cfg(target_os = "windows")]
        {
            use smol::process::windows::CommandExt;
            let mut cmd = smol::process::Command::new(program);
            cmd.creation_flags(CREATE_NO_WINDOW);
            Self(cmd)
        }
        #[cfg(not(target_os = "windows"))]
        Self(smol::process::Command::new(program))
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.0.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.0.args(args);
        self
    }

    pub fn get_args(&self) -> impl Iterator<Item = &OsStr> {
        self.0.get_args()
    }

    pub fn env(&mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> &mut Self {
        self.0.env(key, val);
        self
    }

    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.0.envs(vars);
        self
    }

    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.0.env_remove(key);
        self
    }

    pub fn env_clear(&mut self) -> &mut Self {
        self.0.env_clear();
        self
    }

    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.0.current_dir(dir);
        self
    }

    pub fn stdin(&mut self, cfg: impl Into<Stdio>) -> &mut Self {
        self.0.stdin(cfg.into());
        self
    }

    pub fn stdout(&mut self, cfg: impl Into<Stdio>) -> &mut Self {
        self.0.stdout(cfg.into());
        self
    }

    pub fn stderr(&mut self, cfg: impl Into<Stdio>) -> &mut Self {
        self.0.stderr(cfg.into());
        self
    }

    pub fn kill_on_drop(&mut self, kill_on_drop: bool) -> &mut Self {
        self.0.kill_on_drop(kill_on_drop);
        self
    }

    pub fn spawn(&mut self) -> std::io::Result<Child> {
        #[cfg(any(test, feature = "test-support"))]
        self.notify_observers(ProcessStart::Starting);
        let child = self.0.spawn()?;
        #[cfg(any(test, feature = "test-support"))]
        self.notify_observers(ProcessStart::Started { pid: child.id() });
        Ok(child)
    }

    pub async fn output(&mut self) -> std::io::Result<std::process::Output> {
        #[cfg(any(test, feature = "test-support"))]
        self.notify_observers(ProcessStart::Starting);
        self.0.output().await
    }

    pub async fn status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        #[cfg(any(test, feature = "test-support"))]
        self.notify_observers(ProcessStart::Starting);
        self.0.status().await
    }

    #[cfg(any(test, feature = "test-support"))]
    fn notify_observers(&self, start: ProcessStart) {
        start_observer::notify(self.get_program(), self.get_args(), start);
    }

    pub fn get_program(&self) -> &OsStr {
        self.0.get_program()
    }
}
