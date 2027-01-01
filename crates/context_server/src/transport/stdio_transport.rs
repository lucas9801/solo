use std::path::PathBuf;
use std::pin::Pin;

use anyhow::Result;
use async_trait::async_trait;
use futures::io::{BufReader, BufWriter};
use futures::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, Stream, StreamExt as _,
};
use gpui::{AppContext as _, AsyncApp};

use util::TryFutureExt as _;
use util::process::{Child, UnclaimedChild};
use util::shell::Shell;
use util::shell_builder::ShellBuilder;

use crate::client::{ModelContextServerBinary, StdinPrefix};
use crate::transport::Transport;

pub struct StdioTransport {
    stdout_sender: async_channel::Sender<String>,
    stdin_receiver: async_channel::Receiver<String>,
    stderr_receiver: async_channel::Receiver<String>,
    server: Child,
}

impl StdioTransport {
    pub async fn new(
        binary: ModelContextServerBinary,
        working_directory: &Option<PathBuf>,
        cx: &AsyncApp,
    ) -> Result<Self> {
        let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
            .non_interactive()
            .literal_args();
        let mut command =
            builder.build_std_command(Some(binary.executable.display().to_string()), &binary.args);

        command.envs(binary.env.unwrap_or_default());

        if let Some(working_directory) = working_directory {
            command.current_dir(working_directory);
        }

        let mut server = cx
            .background_spawn(async move {
                UnclaimedChild::spawn(
                    command,
                    std::process::Stdio::piped(),
                    std::process::Stdio::piped(),
                    std::process::Stdio::piped(),
                )
            })
            .await?
            .claim()?;

        let stdin = server.stdin.take().unwrap();
        let stdout = server.stdout.take().unwrap();
        let stderr = server.stderr.take().unwrap();

        let (stdin_sender, stdin_receiver) = async_channel::unbounded::<String>();
        let (stdout_sender, stdout_receiver) = async_channel::unbounded::<String>();
        let (stderr_sender, stderr_receiver) = async_channel::unbounded::<String>();

        let stdin_prefix = binary.stdin_prefix;
        cx.spawn(async move |_| {
            Self::handle_output(stdin, stdin_prefix, stdout_receiver)
                .log_err()
                .await
        })
        .detach();

        cx.spawn(async move |_| Self::handle_input(stdout, stdin_sender).await)
            .detach();

        cx.spawn(async move |_| Self::handle_err(stderr, stderr_sender).await)
            .detach();

        Ok(Self {
            stdout_sender,
            stdin_receiver,
            stderr_receiver,
            server,
        })
    }

    async fn handle_input<Stdout>(stdin: Stdout, inbound_rx: async_channel::Sender<String>)
    where
        Stdout: AsyncRead + Unpin + Send + 'static,
    {
        let mut stdin = BufReader::new(stdin);
        let mut line = String::new();
        while let Ok(n) = stdin.read_line(&mut line).await {
            if n == 0 {
                break;
            }
            if inbound_rx.send(line.clone()).await.is_err() {
                break;
            }
            line.clear();
        }
    }

    async fn handle_output<Stdin>(
        stdin: Stdin,
        stdin_prefix: Option<StdinPrefix>,
        outbound_rx: async_channel::Receiver<String>,
    ) -> Result<()>
    where
        Stdin: AsyncWrite + Unpin + Send + 'static,
    {
        let mut stdin = BufWriter::new(stdin);
        if let Some(StdinPrefix(prefix)) = stdin_prefix {
            stdin.write_all(&prefix).await?;
            stdin.flush().await?;
        }
        let mut pinned_rx = Box::pin(outbound_rx);
        while let Some(message) = pinned_rx.next().await {
            log::trace!("outgoing message: {}", message);

            stdin.write_all(message.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
        }
        Ok(())
    }

    async fn handle_err<Stderr>(stderr: Stderr, stderr_tx: async_channel::Sender<String>)
    where
        Stderr: AsyncRead + Unpin + Send + 'static,
    {
        let mut stderr = BufReader::new(stderr);
        let mut line = String::new();
        while let Ok(n) = stderr.read_line(&mut line).await {
            if n == 0 {
                break;
            }
            if stderr_tx.send(line.clone()).await.is_err() {
                break;
            }
            line.clear();
        }
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn send(&self, message: String) -> Result<()> {
        Ok(self.stdout_sender.send(message).await?)
    }

    fn receive(&self) -> Pin<Box<dyn Stream<Item = String> + Send>> {
        Box::pin(self.stdin_receiver.clone())
    }

    fn receive_err(&self) -> Pin<Box<dyn Stream<Item = String> + Send>> {
        Box::pin(self.stderr_receiver.clone())
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        let _ = self.server.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Client, ContextServerId};
    use gpui::TestAppContext;
    use std::time::Duration;
    use util::command::ProcessStarts;

    #[gpui::test]
    async fn test_starts_servers_off_the_ui_thread(cx: &mut TestAppContext) {
        // The servers are real processes.
        cx.executor().allow_parking();
        // An option of the program that this test doesn't need.
        let marker = "61236";
        let (program, arguments) = if cfg!(windows) {
            ("ping", vec!["-n", "60", "-w", marker, "127.0.0.1"])
        } else {
            ("sleep", vec![marker])
        };
        let start = |cx: &TestAppContext| {
            let binary = ModelContextServerBinary {
                executable: program.into(),
                args: arguments
                    .iter()
                    .map(|argument| argument.to_string())
                    .collect(),
                env: None,
                timeout: None,
                stdin_prefix: None,
            };
            cx.spawn(async move |cx| {
                Client::stdio(ContextServerId("server".into()), binary, &None, cx.clone()).await
            })
        };
        let watch = |cx: &TestAppContext| {
            let executor = cx.executor();
            ProcessStarts::watch(marker, Duration::from_millis(300), move || {
                executor.is_main_thread()
            })
        };

        let starts = watch(cx);
        let client = start(cx).await.expect("start the server");
        assert_eq!(starts.count(), 1);
        starts.assert_off_ui_thread();
        drop(client);
        starts.wait_until_exited(|| cx.executor().tick());
        drop(starts);

        let starts = watch(cx);
        // The server has started, but nobody has received it yet.
        let cancelled = start(cx);
        starts.wait_until_started(|| cx.executor().tick());
        drop(cancelled);
        starts.wait_until_exited(|| cx.executor().tick());
    }
}
