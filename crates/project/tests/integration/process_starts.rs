//! Starting a process can take hundreds of milliseconds, for one because the
//! virus scanner reads the program first, so the UI thread mustn't do it.

use std::{
    ffi::OsStr,
    io::{BufRead as _, Read as _, Write as _},
    time::{Duration, Instant},
};

use collections::HashSet;
use fs::FakeFs;
use futures::{StreamExt as _, channel::mpsc};
use gpui::{Entity, TestAppContext, UpdateGlobal as _};
use language::{BinaryStatus, Buffer, FakeLspAdapter, LspAdapterDelegate as _, rust_lang};
use lsp::LanguageServerBinary;
use project::{
    Project,
    lsp_store::{
        FormatTrigger, LocalLspAdapterDelegate, LspFormatTarget, LspStoreEvent, OpenLspBufferHandle,
    },
};
use serde_json::json;
use settings::SettingsStore;
use tempfile::TempDir;
use util::command::ProcessStarts;

use crate::init_test;

const SLOW_START: Duration = Duration::from_millis(300);
const FAKE_SERVER_MODE: &str = "SOLO_TEST_FAKE_LANGUAGE_SERVER";

/// Not a test of its own: the tests start this binary again, and with
/// `FAKE_SERVER_MODE` set it is a language server.
#[test]
fn fake_language_server_process() {
    match std::env::var(FAKE_SERVER_MODE).as_deref() {
        Ok("run") => run_fake_language_server(),
        Ok("fail") => {
            eprintln!("the fake server can't start");
            // Only makes it likely that this is read before the process ends.
            std::thread::sleep(Duration::from_millis(200));
            std::process::exit(3);
        }
        _ => {}
    }
}

fn run_fake_language_server() {
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        let mut length = None;
        let mut line = String::new();
        while input.read_line(&mut line).is_ok_and(|read| read > 0) && !line.trim().is_empty() {
            if let Some(value) = line.strip_prefix("Content-Length:") {
                length = value.trim().parse::<usize>().ok();
            }
            line.clear();
        }
        let Some(length) = length else {
            // Outlive the closed pipe, so that a server nobody stopped is noticed.
            std::thread::sleep(Duration::from_secs(60));
            std::process::exit(4);
        };
        let mut message = vec![0; length];
        input.read_exact(&mut message).unwrap();
        let message: serde_json::Value = serde_json::from_slice(&message).unwrap();
        if message["method"] == "exit" {
            std::process::exit(0);
        }
        if let Some(id) = message.get("id") {
            let result = if message["method"] == "initialize" {
                json!({ "capabilities": {} })
            } else {
                json!(null)
            };
            let response = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
            // The test harness may have left an unfinished line.
            write!(
                output,
                "\nContent-Length: {}\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
            output.flush().unwrap();
        }
    }
}

#[gpui::test]
async fn test_starts_language_servers_off_the_ui_thread(cx: &mut TestAppContext) {
    let starts = slow_starts("off-ui-thread", cx);
    let test = LanguageServerTest::new(&["fake-server"], "run", "off-ui-thread", cx).await;
    let mut added_servers = test.added_servers(cx);

    let _buffer = test.open_buffer(cx).await;
    added_servers.next().await;

    assert_eq!(starts.count(), 1);
    starts.assert_off_ui_thread();
    assert_eq!(test.running_servers(cx), ["fake-server"]);
}

#[gpui::test]
async fn test_starts_several_language_servers_at_once(cx: &mut TestAppContext) {
    let names = ["first-server", "second-server", "third-server"];
    let starts = slow_starts("several-servers", cx);
    let test = LanguageServerTest::new(&names, "run", "several-servers", cx).await;
    let mut added_servers = test.added_servers(cx);

    let buffer = test.open_buffer(cx).await;
    for _ in names {
        added_servers.next().await;
    }

    assert_eq!(starts.count(), 3);
    starts.assert_off_ui_thread();
    assert_eq!(
        test.running_servers(cx),
        names,
        "the servers keep the order of the settings"
    );

    let LanguageServerTest { project, .. } = test;
    drop((buffer, project));
    cx.update(|_| {});
    starts.wait_until_exited(|| cx.executor().tick());
}

#[gpui::test]
async fn test_reports_a_language_server_that_exits_at_once(cx: &mut TestAppContext) {
    let starts = slow_starts("failing-server", cx);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let test = LanguageServerTest::new(&["fake-server"], "fail", "failing-server", cx).await;
        let error = test.failure(cx).await;
        if error.contains("\n-- stderr --\n") && error.contains("the fake server can't start") {
            break;
        }
        // The end of the process can be noticed before its last words are read,
        // then the next start has to show them.
        assert!(Instant::now() < deadline, "{error}");
    }
    starts.wait_until_exited(|| cx.executor().tick());
}

#[gpui::test]
async fn test_reports_a_language_server_that_is_missing(cx: &mut TestAppContext) {
    let test = LanguageServerTest::new(&["fake-server"], "run", "missing-server", cx).await;
    let missing_program = test.root.path().join("missing-language-server.exe");
    set_language_servers(&["fake-server"], json!({ "path": missing_program }), cx);
    let error = test.failure(cx).await;
    assert!(
        error.starts_with("failed to spawn command ") && error.contains("missing-language-server"),
        "{error}"
    );
    assert!(!error.contains("-- stderr --"), "{error}");
}

/// The process has started here, but the project hasn't received it yet. Only a
/// real background thread can still be starting one, `util::process` tests that.
#[gpui::test]
async fn test_closing_a_project_stops_a_starting_language_server(cx: &mut TestAppContext) {
    let starts = slow_starts("closed-while-starting", cx);
    let test = LanguageServerTest::new(&["fake-server"], "run", "closed-while-starting", cx).await;
    let buffer = test.project.update(cx, |project, cx| {
        project.open_local_buffer_with_lsp(test.root.path().join("main.rs"), cx)
    });

    starts.wait_until_started(|| cx.executor().tick());
    let LanguageServerTest { project, .. } = test;
    let project_handle = project.downgrade();
    drop((buffer, project));
    cx.update(|_| {});
    project_handle.assert_released();

    starts.wait_until_exited(|| cx.executor().tick());
    assert_eq!(starts.count(), 1, "nothing was started after closing");
}

/// Like closing the project, this stops a server that has started already.
#[gpui::test]
async fn test_stopping_a_starting_language_server(cx: &mut TestAppContext) {
    let starts = slow_starts("stopped-server", cx);
    let test = LanguageServerTest::new(&["fake-server"], "run", "stopped-server", cx).await;
    let _buffer = test.project.update(cx, |project, cx| {
        project.open_local_buffer_with_lsp(test.root.path().join("main.rs"), cx)
    });

    starts.wait_until_started(|| cx.executor().tick());
    test.project.update(cx, |project, cx| {
        project
            .lsp_store()
            .update(cx, |lsp_store, cx| lsp_store.stop_all_language_servers(cx));
    });

    starts.wait_until_exited(|| cx.executor().tick());
    assert_eq!(starts.count(), 1, "nothing was started after stopping");
    assert_eq!(test.running_servers(cx), Vec::<String>::new());
}

#[gpui::test]
async fn test_runs_external_formatters_off_the_ui_thread(cx: &mut TestAppContext) {
    // Prints all lines but those with the marker.
    #[cfg(windows)]
    let (command, arguments) = ("findstr", ["/V", "slow-formatter"]);
    #[cfg(not(windows))]
    let (command, arguments) = ("grep", ["-v", "slow-formatter"]);

    let starts = slow_starts("slow-formatter", cx);
    let test = LanguageServerTest::new(&[], "run", "slow-formatter", cx).await;
    set_user_settings(
        json!({
            "load_direnv": "disabled",
            "formatter": { "external": { "command": command, "arguments": arguments } },
        }),
        cx,
    );
    let (buffer, _handle) = test.open_buffer(cx).await;
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// slow-formatter\n")], None, cx);
    });
    let format = |cx: &mut TestAppContext| {
        test.project.update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                LspFormatTarget::Buffers,
                false,
                FormatTrigger::Manual,
                cx,
            )
        })
    };

    format(cx).await.unwrap();
    assert_eq!(starts.count(), 1);
    starts.assert_off_ui_thread();
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn main() {}\n"
    );

    set_user_settings(
        json!({
            "load_direnv": "disabled",
            "formatter": { "external": { "command": "missing-formatter-program" } },
        }),
        cx,
    );
    format(cx).await.ok();
    let failure = test.project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .last_formatting_failure()
            .map(str::to_string)
    });
    let failure = failure.expect("a formatter that doesn't start is a failure");
    assert!(
        failure.contains("Failed to format buffer via external command: missing-formatter-program"),
        "{failure}"
    );
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn main() {}\n"
    );
}

#[gpui::test]
async fn test_checks_programs_off_the_ui_thread(cx: &mut TestAppContext) {
    let starts = slow_starts("checked-program", cx);
    let test = LanguageServerTest::new(&[], "run", "checked-program", cx).await;
    let delegate = test.project.update(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        LocalLspAdapterDelegate::new(
            project.languages().clone(),
            project.environment(),
            project.lsp_store().downgrade(),
            &worktree,
            project.client().http_client(),
            project.fs().clone(),
            cx,
        )
    });
    let program = |mode: &str| LanguageServerBinary {
        path: std::env::current_exe().unwrap(),
        arguments: fake_server_arguments("checked-program")
            .into_iter()
            .map(Into::into)
            .collect(),
        env: Some(
            [(FAKE_SERVER_MODE.to_string(), mode.to_string())]
                .into_iter()
                .collect(),
        ),
    };

    let check = |mode: &str| {
        let delegate = delegate.clone();
        let program = program(mode);
        cx.spawn(async move |_| delegate.try_exec(program).await)
    };
    let (works, fails) = (check("neither"), check("fail"));
    works.await.unwrap();
    let error = fails.await.unwrap_err().to_string();
    assert!(error.contains("the fake server can't start"), "{error}");
    assert_eq!(starts.count(), 2);
    starts.assert_off_ui_thread();

    let missing = cx.spawn(async move |_| {
        let program = std::env::current_exe().unwrap();
        let found = delegate.which(program.as_os_str()).await;
        assert_eq!(found, Some(program));
        delegate.which(OsStr::new("a-missing-program")).await
    });
    assert_eq!(missing.await, None);
}

/// Makes starting a process that has `marker` among its arguments take
/// `SLOW_START`.
fn slow_starts(marker: &str, cx: &TestAppContext) -> ProcessStarts {
    let executor = cx.executor();
    ProcessStarts::watch(marker, SLOW_START, move || executor.is_main_thread())
}

struct LanguageServerTest {
    project: Entity<Project>,
    root: TempDir,
}

impl LanguageServerTest {
    /// A project with a Rust file and `servers` for it, which are all this
    /// binary in `mode`. The marker is one of their arguments.
    async fn new(
        servers: &[&'static str],
        mode: &str,
        marker: &str,
        cx: &mut TestAppContext,
    ) -> Self {
        init_test(cx);
        // The servers are real processes.
        cx.executor().allow_parking();
        set_language_servers(
            servers,
            json!({
                "path": std::env::current_exe().unwrap(),
                "arguments": fake_server_arguments(marker),
                "env": { FAKE_SERVER_MODE: mode },
            }),
            cx,
        );

        // The processes start in the project's folder, so it has to exist.
        let root = tempfile::tempdir().unwrap();
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root.path(), json!({ "main.rs": "fn main() {}\n" }))
            .await;
        let project = Project::test(fs, [root.path()], cx).await;
        project.read_with(cx, |project, _| {
            let languages = project.languages();
            languages.add(rust_lang());
            for &name in servers {
                languages.register_fake_lsp_adapter(
                    "Rust",
                    FakeLspAdapter {
                        name,
                        ..Default::default()
                    },
                );
            }
        });
        Self { project, root }
    }

    async fn open_buffer(&self, cx: &mut TestAppContext) -> (Entity<Buffer>, OpenLspBufferHandle) {
        let path = self.root.path().join("main.rs");
        self.project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path, cx)
            })
            .await
            .unwrap()
    }

    /// Gets a message for every language server that has started.
    fn added_servers(&self, cx: &mut TestAppContext) -> mpsc::UnboundedReceiver<()> {
        let (sender, receiver) = mpsc::unbounded();
        let lsp_store = self.project.read_with(cx, |project, _| project.lsp_store());
        cx.update(|cx| {
            cx.subscribe(&lsp_store, move |_, event: &LspStoreEvent, _| {
                if matches!(event, LspStoreEvent::LanguageServerAdded(..)) {
                    sender.unbounded_send(()).ok();
                }
            })
            .detach();
        });
        receiver
    }

    /// Opens the file and waits until its language server failed to start.
    async fn failure(&self, cx: &mut TestAppContext) -> String {
        let (mut statuses, _subscription) = self.project.read_with(cx, |project, _| {
            project.languages().language_server_binary_statuses()
        });
        let _buffer = self.open_buffer(cx).await;
        while let Some((_, name, status)) = statuses.next().await {
            assert_eq!(name.0.to_string(), "fake-server");
            if let BinaryStatus::Failed { error } = status {
                return error;
            }
        }
        panic!("the registry is gone");
    }

    fn running_servers(&self, cx: &TestAppContext) -> Vec<String> {
        self.project.read_with(cx, |project, cx| {
            project
                .lsp_store()
                .read(cx)
                .language_server_statuses()
                .map(|(_, status)| status.name.0.to_string())
                .collect()
        })
    }
}

fn fake_server_arguments(marker: &str) -> [&str; 4] {
    [
        "process_starts::fake_language_server_process",
        "--exact",
        "--nocapture",
        marker,
    ]
}

fn set_language_servers(names: &[&str], binary: serde_json::Value, cx: &mut TestAppContext) {
    let servers = names
        .iter()
        .map(|name| (name.to_string(), json!({ "binary": binary })))
        .collect::<serde_json::Map<_, _>>();
    set_user_settings(
        json!({
            // Capturing the environment starts a shell.
            "load_direnv": "disabled",
            "languages": { "Rust": { "language_servers": names } },
            "lsp": servers,
        }),
        cx,
    );
}

fn set_user_settings(settings: serde_json::Value, cx: &mut TestAppContext) {
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(&settings.to_string(), cx)
                .expect("valid settings");
        });
    });
}
