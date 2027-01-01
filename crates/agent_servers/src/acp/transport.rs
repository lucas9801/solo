use super::debug_log::{AcpDebugLog, AcpDebugMessageDirection};
use anyhow::{Context as _, Result};
use futures::{
    AsyncBufReadExt as _, AsyncWriteExt as _, FutureExt as _, Sink, StreamExt as _,
    future::BoxFuture, io::BufReader, stream::BoxStream,
};
use gpui::{AppContext as _, AsyncApp, Entity};
use project::{Project, agent_server_store::AgentServerCommand};
use remote::command::RemoteCommand;
use std::{io, pin::Pin, process::Stdio};
use task::{Shell, ShellBuilder};
use util::{
    ResultExt as _,
    process::{Child, UnclaimedChild},
};

pub(super) struct OwnedChild(pub Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.0.kill().log_err();
    }
}

pub(super) struct StdioProcess {
    pub child: Child,
    pub incoming: BoxStream<'static, io::Result<String>>,
    pub outgoing: Pin<Box<dyn Sink<String, Error = io::Error> + Send>>,
    // The connection owns when this starts and when it is cancelled.
    pub stderr: BoxFuture<'static, Result<()>>,
    pub debug_log: AcpDebugLog,
}

pub(super) async fn spawn_stdio(
    project: &Entity<Project>,
    command: AgentServerCommand,
    cx: &AsyncApp,
) -> Result<StdioProcess> {
    let root_dir = project.read_with(cx, |project, cx| {
        project
            .default_path_list(cx)
            .ordered_paths()
            .next()
            .cloned()
    });
    let remote_command = project.read_with(cx, |project, cx| {
        project
            .remote_client()
            .map(|client| {
                client.read(cx).build_stdio_command(RemoteCommand {
                    program: command.path.display().to_string(),
                    args: command.args.clone(),
                    env: command.env.clone().unwrap_or_default(),
                    working_dir: root_dir.as_ref().map(|path| path.display().to_string()),
                })
            })
            .transpose()
    })?;
    let (path, arguments, environment, command_input) = match remote_command {
        Some((template, input)) => (template.program, template.args, template.env, Some(input)),
        None => (
            command.path.display().to_string(),
            command.args,
            command.env.unwrap_or_default(),
            None,
        ),
    };

    let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
        .non_interactive()
        .literal_args();
    let mut child = builder.build_std_command(Some(path.clone()), &arguments);
    child.envs(environment);
    if let Some(cwd) = project.read_with(cx, |project, _cx| {
        if project.is_local() {
            root_dir.as_ref()
        } else {
            None
        }
    }) {
        child.current_dir(cwd);
    }
    let mut child = cx
        .background_spawn(async move {
            UnclaimedChild::spawn(child, Stdio::piped(), Stdio::piped(), Stdio::piped())
        })
        .await?
        .claim()?;

    let stdout = child.stdout.take().context("Failed to take stdout")?;
    let stdin = child.stdin.take().context("Failed to take stdin")?;
    let stderr = child.stderr.take().context("Failed to take stderr")?;
    log::debug!(
        "Spawning external agent server: {:?}, {:?}",
        path,
        arguments
    );
    log::trace!("Spawned (pid: {})", child.id());

    let debug_log = AcpDebugLog::default();
    let incoming = BufReader::new(stdout)
        .lines()
        .inspect({
            let debug_log = debug_log.clone();
            move |result| match result {
                Ok(line) => debug_log.record_line(AcpDebugMessageDirection::Incoming, line),
                Err(error) => {
                    log::warn!("ACP transport read error: {error}");
                }
            }
        })
        .boxed();

    let outgoing = Box::pin(futures::sink::unfold(
        (Box::pin(stdin), debug_log.clone(), command_input),
        async move |(mut writer, debug_log, mut command_input), line: String| {
            if let Some(input) = command_input.take() {
                writer.write_all(&input).await?;
            }
            debug_log.record_line(AcpDebugMessageDirection::Outgoing, &line);
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            Ok::<_, io::Error>((writer, debug_log, command_input))
        },
    ));

    let stderr = {
        let debug_log = debug_log.clone();
        async move {
            let mut stderr = BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(bytes_read) = stderr.read_line(&mut line).await
                && bytes_read > 0
            {
                let trimmed = line.trim_end_matches(['\n', '\r']);
                log::warn!("agent stderr: {trimmed}");
                debug_log.record_line(AcpDebugMessageDirection::Stderr, trimmed);
                line.clear();
            }
            Ok(())
        }
        .boxed()
    };

    Ok(StdioProcess {
        child,
        incoming,
        outgoing,
        stderr,
        debug_log,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::acp::AcpDebugMessageContent;
    use collections::HashMap;
    use futures::SinkExt as _;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn repeated_spawns_preserve_command_and_stdio(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("create working directory");
        let expected_directory = directory
            .path()
            .canonicalize()
            .expect("resolve working directory");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        let command = AgentServerCommand {
            path: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"printf '%s\n' "$ACP_TRANSPORT_TEST"; pwd -P; printf 'transport stderr\r\n' >&2; IFS= read -r line && printf '%s\n' "$line""#.into(),
            ],
            env: Some(HashMap::from_iter([(
                "ACP_TRANSPORT_TEST".into(),
                "value with spaces and $literal".into(),
            )])),
        };

        for attempt in 0..2 {
            let StdioProcess {
                mut child,
                mut incoming,
                mut outgoing,
                stderr,
                debug_log,
            } = spawn_stdio(&project, command.clone(), &cx.to_async())
                .await
                .expect("spawn fresh transport");
            let stderr_task = cx.background_executor.spawn(stderr);
            let params = serde_json::json!({ "attempt": attempt });
            let request = serde_json::json!({
                "jsonrpc": "2.0",
                "id": attempt,
                "method": "transport/test",
                "params": params,
            })
            .to_string();
            let exchange = async {
                outgoing.send(request.clone()).await.expect("write request");
                drop(outgoing);

                let mut output = Vec::new();
                while let Some(line) = incoming.next().await {
                    output.push(line.expect("read output"));
                }
                assert_eq!(
                    output,
                    [
                        "value with spaces and $literal".to_string(),
                        expected_directory.to_string_lossy().into_owned(),
                        request,
                    ]
                );
                assert!(child.status().await.expect("wait for process").success());
                stderr_task.await.expect("read stderr");
            }
            .fuse();
            let timeout = cx
                .background_executor
                .timer(std::time::Duration::from_secs(5))
                .fuse();
            futures::pin_mut!(exchange, timeout);
            futures::select! {
                _ = exchange => {}
                _ = timeout => panic!("timed out waiting for stdio exchange on attempt {attempt}"),
            }

            let (messages, _receiver) = debug_log.subscribe();
            assert_eq!(messages.len(), 3, "each process must have its own log");
            for direction in [
                AcpDebugMessageDirection::Outgoing,
                AcpDebugMessageDirection::Incoming,
            ] {
                assert!(messages.iter().any(|message| {
                    message.direction == direction
                        && matches!(
                            &message.message,
                            AcpDebugMessageContent::Request { method, params: Some(recorded), .. }
                                if method.as_ref() == "transport/test" && recorded == &params
                        )
                }));
            }
            assert!(messages.iter().any(|message| {
                message.direction == AcpDebugMessageDirection::Stderr
                    && matches!(
                        &message.message,
                        AcpDebugMessageContent::Stderr { line } if line.as_ref() == "transport stderr"
                    )
            }));
        }
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use gpui::TestAppContext;
    use std::time::Duration;
    use util::command::ProcessStarts;

    #[gpui::test]
    async fn test_starts_agents_off_the_ui_thread(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        // The agents are real processes.
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("create working directory");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        // An option of the program that this test doesn't need.
        let marker = "61237";
        let (program, arguments) = if cfg!(windows) {
            ("ping", vec!["-n", "60", "-w", marker, "127.0.0.1"])
        } else {
            ("sleep", vec![marker])
        };
        let start = |cx: &TestAppContext| {
            let project = project.clone();
            let command = AgentServerCommand {
                path: program.into(),
                args: arguments
                    .iter()
                    .map(|argument| argument.to_string())
                    .collect(),
                env: None,
            };
            cx.spawn(async move |cx| {
                let process = spawn_stdio(&project, command, &cx).await?;
                anyhow::Ok(OwnedChild(process.child))
            })
        };
        let watch = |cx: &TestAppContext| {
            let executor = cx.executor();
            ProcessStarts::watch(marker, Duration::from_millis(300), move || {
                executor.is_main_thread()
            })
        };

        let starts = watch(cx);
        let agent = start(cx).await.expect("start the agent");
        assert_eq!(starts.count(), 1);
        starts.assert_off_ui_thread();
        drop(agent);
        starts.wait_until_exited(|| cx.executor().tick());
        drop(starts);

        let starts = watch(cx);
        // The agent has started, but nobody has received it yet.
        let cancelled = start(cx);
        starts.wait_until_started(|| cx.executor().tick());
        drop(cancelled);
        starts.wait_until_exited(|| cx.executor().tick());
    }
}
