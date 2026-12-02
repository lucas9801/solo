//! SOLO: Solo's IDE tools for agents running in its terminals: an MCP
//! server (streamable HTTP, on the loopback interface) with read-only
//! `workspace_symbols`, `go_to_definition`, `find_references` and
//! `diagnostics`, answered by the language servers Solo already runs, so an
//! agent can ask them instead of grepping, without starting its own; and the
//! `browser_*` tools, which let it use Solo's browser (see
//! `browser::agent_browser`) in tabs of this workspace's window only.
//!
//! Each workspace (project) gets its own random token the first time one of
//! its terminals starts, handed only to its terminals (see
//! `terminal::ide_tools`, which also passes the server to Claude Code and
//! Codex): a request answers only about the workspace whose token it
//! carries, and one without a valid token gets nothing. The server starts
//! with the first such terminal and runs until Solo quits. The
//! `terminal.ide_tools` setting turns it off: new terminals don't get it,
//! and requests from older ones are refused.

mod http;
mod mcp;
mod tools;

use std::{cell::RefCell, rc::Rc};

use collections::HashMap;
use futures::{StreamExt as _, channel::mpsc};
use browser::BrowserSettings;
use gpui::{AnyWeakEntity, App, AsyncApp, EntityId, WeakEntity};
use project::Project;
use settings::Settings as _;
use terminal::{ide_tools::Endpoint, terminal_settings::TerminalSettings};

use crate::http::{Call, Reply};
use crate::tools::{IdeTools, OpenBuffers};

/// One workspace's tools.
struct Workspace {
    project: WeakEntity<Project>,
    open: OpenBuffers,
}

#[derive(Default)]
struct State {
    /// The server's URL, once it's started.
    url: Option<String>,
    tokens: HashMap<EntityId, String>,
    workspaces: HashMap<String, Workspace>,
}

pub fn init(cx: &mut App) {
    let state = Rc::new(RefCell::new(State::default()));
    cx.set_global(terminal::ide_tools::Provider(Rc::new(
        move |project: AnyWeakEntity, cx: &mut App| endpoint(&state, project, cx),
    )));
}

/// The endpoint of `project`'s workspace, starting the server and making
/// the workspace's token if need be.
fn endpoint(state: &Rc<RefCell<State>>, project: AnyWeakEntity, cx: &mut App) -> Option<Endpoint> {
    let project = project.upgrade()?.downcast::<Project>().ok()?;
    if state.borrow().url.is_none() {
        let (sender, receiver) = mpsc::unbounded();
        let url = http::start(sender)
            .map_err(|error| log::warn!("failed to start Solo's IDE tools server: {error}"))
            .ok()?;
        state.borrow_mut().url = Some(url);
        let state = state.clone();
        cx.spawn(async move |cx| serve(state, receiver, cx).await)
            .detach();
    }
    let mut state_ref = state.borrow_mut();
    let state_ref = &mut *state_ref;
    let id = project.entity_id();
    let token = match state_ref.tokens.get(&id) {
        Some(token) => token.clone(),
        None => {
            let token = random_token();
            state_ref.tokens.insert(id, token.clone());
            state_ref.workspaces.insert(
                token.clone(),
                Workspace {
                    project: project.downgrade(),
                    open: OpenBuffers::default(),
                },
            );
            let state = state.clone();
            cx.observe_release(&project, move |_, _| {
                let mut state = state.borrow_mut();
                if let Some(token) = state.tokens.remove(&id) {
                    state.workspaces.remove(&token);
                }
            })
            .detach();
            token
        }
    };
    Some(Endpoint {
        url: state_ref.url.clone()?,
        token,
    })
}

/// Answers the server's calls, each in its own task.
async fn serve(
    state: Rc<RefCell<State>>,
    mut calls: mpsc::UnboundedReceiver<Call>,
    cx: &mut AsyncApp,
) {
    while let Some(call) = calls.next().await {
        let state = state.clone();
        cx.spawn(async move |cx| {
            let reply = answer(&state, call.token, call.agent, call.messages, cx).await;
            call.reply.send(reply).ok();
        })
        .detach();
    }
}

async fn answer(
    state: &Rc<RefCell<State>>,
    token: Option<String>,
    agent: String,
    messages: serde_json::Value,
    cx: &mut AsyncApp,
) -> Reply {
    let workspace = token.and_then(|token| {
        let state = state.borrow();
        let workspace = state.workspaces.get(&token)?;
        Some((workspace.project.upgrade()?, workspace.open.clone()))
    });
    let Some((project, open)) = workspace else {
        return Reply::Unauthorized;
    };
    if !cx.update(|cx| TerminalSettings::get_global(cx).ide_tools) {
        return Reply::Forbidden(
            "Solo's IDE tools are turned off (the terminal.ide_tools setting).",
        );
    }
    let browser_tools = cx.update(|cx| BrowserSettings::get_global(cx).agent_browser);
    let instructions = cx.update(|cx| instructions(&project, browser_tools, cx));
    let browser_request = browser::agent_browser::Request {
        project: project.clone(),
        agent,
    };
    let tools = IdeTools::new(project, open);
    let (batch, messages) = match messages {
        serde_json::Value::Array(messages) => (true, messages),
        message => (false, vec![message]),
    };
    let mut answers = Vec::new();
    for message in &messages {
        match mcp::dispatch(message, &instructions, browser_tools) {
            mcp::Incoming::Respond(answer) => answers.push(answer),
            mcp::Incoming::Nothing => {}
            mcp::Incoming::CallTool {
                id,
                name,
                arguments,
            } => {
                let output = if browser::agent_browser::is_browser_tool(&name) {
                    browser::agent_browser::call(&browser_request, &name, arguments, cx).await
                } else {
                    tools.call(&name, arguments, cx).await
                };
                answers.push(mcp::tool_result(id, output));
            }
        }
    }
    match (batch, answers.len()) {
        (_, 0) => Reply::Accepted,
        (false, _) => Reply::Json(answers.swap_remove(0)),
        (true, _) => Reply::Json(serde_json::Value::Array(answers)),
    }
}

/// What the server tells agents when they connect: what the tools are for,
/// where the workspace is, and (the `agent_cli_prompt` setting) that
/// `solo-cli agent` reaches the agents in the other terminals.
fn instructions(project: &gpui::Entity<Project>, browser_tools: bool, cx: &App) -> String {
    let roots: Vec<String> = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned())
        .collect();
    let mut text = format!(
        "Solo's IDE tools: the language servers of the Solo workspace this terminal belongs to ({}). \
         To find where something is defined or used, prefer workspace_symbols, go_to_definition and \
         find_references to grep: they follow the code, not the text. Paths are relative to the \
         workspace root. Those tools are read-only.",
        roots.join(", ")
    );
    if browser_tools {
        text.push(' ');
        text.push_str(browser::agent_browser::INSTRUCTIONS);
    }
    let settings = TerminalSettings::get_global(cx);
    if let Some(agent_cli) =
        terminal::ide_tools::agent_cli_instructions(settings.agent_cli_prompt, settings.agent_control)
    {
        text.push(' ');
        text.push_str(agent_cli);
    }
    text
}

/// 128 random bits, in hex.
fn random_token() -> String {
    use rand::{Rng as _, SeedableRng as _};
    let bytes: [u8; 16] = rand::rngs::StdRng::from_os_rng().random();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use browser::BrowserView;
    use gpui::{AppContext as _, BorrowAppContext as _, Entity, TestAppContext, VisualTestContext};
    use serde_json::{Value, json};
    use settings::SettingsStore;
    use workspace::Workspace;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            browser::init(cx);
            util::i18n::set_language(util::i18n::Language::English);
        });
    }

    struct Window {
        workspaces: [Entity<Workspace>; 2],
        projects: [Entity<Project>; 2],
    }

    /// Two projects in one window, each with its own workspace.
    async fn two_projects(cx: &mut TestAppContext) -> (Window, &mut VisualTestContext) {
        init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        let first = Project::test(fs.clone(), [], cx).await;
        let second = Project::test(fs, [], cx).await;
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(first.clone(), window, cx)
        });
        let first_workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let second_workspace = multi.update_in(cx, |multi, window, cx| {
            let second_workspace = multi.test_add_workspace(second.clone(), window, cx);
            multi.activate(first_workspace.clone(), None, window, cx);
            second_workspace
        });
        (
            Window {
                workspaces: [first_workspace, second_workspace],
                projects: [first, second],
            },
            cx,
        )
    }

    fn share_a_tab(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> u64 {
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let weak = cx.entity().downgrade();
            let view = cx.new(|cx| BrowserView::new(None, weak, window, cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        view.update(cx, |view, cx| view.share_with_agents(true, cx));
        view.entity_id().as_u64()
    }

    async fn ask(
        state: &Rc<RefCell<State>>,
        token: Option<&str>,
        message: Value,
        cx: &mut VisualTestContext,
    ) -> Reply {
        let state = state.clone();
        let token = token.map(str::to_string);
        let task = cx.spawn(|mut cx| async move {
            answer(&state, token, "claude".to_string(), message, &mut cx).await
        });
        cx.run_until_parked();
        task.await
    }

    fn call(name: &str, arguments: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}})
    }

    fn reply_text(reply: Reply) -> (String, bool) {
        let Reply::Json(answer) = reply else {
            panic!("not an answer: {reply:?}")
        };
        (
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            answer["result"]["isError"].as_bool().unwrap_or(false),
        )
    }

    #[gpui::test]
    async fn test_browser_calls_need_the_projects_token(cx: &mut TestAppContext) {
        let (window, cx) = two_projects(cx).await;
        let state = Rc::new(RefCell::new(State::default()));
        let endpoints: Vec<Endpoint> = window
            .projects
            .iter()
            .map(|project| {
                cx.update(|_, cx| endpoint(&state, project.downgrade().into(), cx))
                    .expect("an endpoint")
            })
            .collect();
        assert_ne!(endpoints[0].token, endpoints[1].token);
        let tab = share_a_tab(&window.workspaces[0], cx);
        let other_tab = share_a_tab(&window.workspaces[1], cx);
        let tabs = call("browser_tabs", json!({}));

        // No token, a made-up one, and one the server never gave out.
        for token in [None, Some("nope"), Some("")] {
            assert_eq!(ask(&state, token, tabs.clone(), cx).await, Reply::Unauthorized, "{token:?}");
        }
        assert_eq!(
            ask(&state, Some("nope"), call("browser_open", json!({"url": "localhost:1"})), cx).await,
            Reply::Unauthorized
        );

        // Each project's token reaches its own tabs only.
        let (first, error) = reply_text(ask(&state, Some(&endpoints[0].token), tabs.clone(), cx).await);
        assert!(!error);
        assert!(first.contains(&format!("tab {tab}:")), "{first}");
        assert!(!first.contains(&format!("tab {other_tab}:")), "{first}");
        let (second, _) = reply_text(ask(&state, Some(&endpoints[1].token), tabs, cx).await);
        assert!(second.contains(&format!("tab {other_tab}:")), "{second}");
        assert!(!second.contains(&format!("tab {tab}:")), "{second}");
        let (read, error) = reply_text(
            ask(&state, Some(&endpoints[1].token), call("browser_read", json!({"tab": tab})), cx).await,
        );
        assert!(error && read.starts_with("No tab"), "{read}");
    }

    /// What an agent is told when it connects, for each setting the
    /// solo-cli sentence depends on, starting from the default settings.
    #[gpui::test]
    async fn test_agents_are_told_about_solo_cli_unless_turned_off(cx: &mut TestAppContext) {
        use terminal::terminal_settings::AgentControl;

        let (window, cx) = two_projects(cx).await;
        let state = Rc::new(RefCell::new(State::default()));
        let endpoint = cx
            .update(|_, cx| endpoint(&state, window.projects[0].downgrade().into(), cx))
            .unwrap();
        async fn instructions_for(
            state: &Rc<RefCell<State>>,
            token: &str,
            cx: &mut VisualTestContext,
        ) -> String {
            let initialize =
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
            let Reply::Json(answer) = ask(state, Some(token), initialize, cx).await else {
                panic!("no answer to initialize")
            };
            answer["result"]["instructions"]
                .as_str()
                .expect("instructions")
                .to_string()
        }
        let token = endpoint.token.clone();
        let set = |cx: &mut VisualTestContext,
                   prompt: Option<bool>,
                   control: Option<AgentControl>,
                   browser_tools: Option<bool>| {
            cx.update(|_, cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |content| {
                        let terminal = content.terminal.get_or_insert_default();
                        terminal.agent_cli_prompt = prompt;
                        terminal.agent_control = control;
                        content.browser.get_or_insert_default().agent_browser = browser_tools;
                    });
                });
            });
        };
        let full = "With solo-cli agent you can list the agents in the other Solo terminals, \
                    send them prompts, wait for them and read their answers. \
                    Run solo-cli agent help first to see how.";
        let read_only = "With solo-cli agent you can list the agents in the other Solo terminals, \
                         wait for them and read their answers. \
                         Run solo-cli agent help first to see how.";

        // As a new user has it: nothing was set.
        let text = instructions_for(&state, &token, cx).await;
        let ide = text.find("Solo's IDE tools:").expect("the IDE tools' instructions");
        let browser = text.find("Browser: to look things up").expect("the browser's");
        let agent_cli = text.find(full).expect("the solo-cli sentence");
        assert!(ide < browser && browser < agent_cli, "{text}");
        assert!(text.ends_with(full), "{text}");
        assert!(text[..agent_cli].ends_with(" You are in a terminal of Solo. "), "{text}");

        // Without the browser tools, right after the IDE tools'.
        set(cx, None, None, Some(false));
        let text = instructions_for(&state, &token, cx).await;
        assert!(!text.contains("browser_open"), "{text}");
        assert!(text.contains("Those tools are read-only. You are in a terminal of Solo. With solo-cli"), "{text}");
        assert!(text.ends_with(full), "{text}");

        // Read-only: nothing about sending prompts.
        for browser_tools in [Some(false), None] {
            set(cx, None, Some(AgentControl::ReadOnly), browser_tools);
            let text = instructions_for(&state, &token, cx).await;
            assert!(text.ends_with(read_only), "{text}");
            assert!(!text.contains("send them prompts"), "{text}");
            assert_eq!(text.contains("browser_open"), browser_tools.is_none(), "{text}");
        }

        // Explicitly on, with full control.
        set(cx, Some(true), Some(AgentControl::Full), None);
        assert!(instructions_for(&state, &token, cx).await.ends_with(full));

        // Off, or agents can't use solo-cli at all: not a word of it.
        for (prompt, control) in [
            (Some(false), None),
            (Some(false), Some(AgentControl::ReadOnly)),
            (None, Some(AgentControl::Off)),
            (Some(true), Some(AgentControl::Off)),
        ] {
            for browser_tools in [None, Some(false)] {
                set(cx, prompt, control, browser_tools);
                let text = instructions_for(&state, &token, cx).await;
                assert!(!text.contains("solo-cli"), "{prompt:?} {control:?}: {text}");
                assert!(!text.contains("terminal of Solo"), "{text}");
                assert!(text.starts_with("Solo's IDE tools:"), "{text}");
            }
        }
    }

    #[gpui::test]
    async fn test_the_browser_tools_are_listed_by_default_and_can_be_turned_off(
        cx: &mut TestAppContext,
    ) {
        let (window, cx) = two_projects(cx).await;
        let state = Rc::new(RefCell::new(State::default()));
        let endpoint = cx
            .update(|_, cx| endpoint(&state, window.projects[0].downgrade().into(), cx))
            .unwrap();
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let names = |reply: Reply| -> Vec<String> {
            let Reply::Json(answer) = reply else { panic!() };
            answer["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_string())
                .collect()
        };

        // As a new user has it: nothing was switched on.
        let listed = names(ask(&state, Some(&endpoint.token), list.clone(), cx).await);
        for name in browser::agent_browser::TOOL_NAMES {
            assert!(listed.contains(&name.to_string()), "{name} is not listed");
        }
        assert!(listed.contains(&"workspace_symbols".to_string()));
        let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        let Reply::Json(answer) = ask(&state, Some(&endpoint.token), initialize.clone(), cx).await else {
            panic!()
        };
        assert!(answer["result"]["instructions"].as_str().unwrap().contains("browser_open"));

        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    content.browser.get_or_insert_default().agent_browser = Some(false);
                });
            });
        });
        let listed = names(ask(&state, Some(&endpoint.token), list.clone(), cx).await);
        assert!(listed.iter().all(|name| !name.starts_with("browser_")), "{listed:?}");
        assert!(listed.contains(&"diagnostics".to_string()));
        let Reply::Json(answer) = ask(&state, Some(&endpoint.token), initialize, cx).await else {
            panic!()
        };
        assert!(!answer["result"]["instructions"].as_str().unwrap().contains("browser_open"));
        let (text, error) = reply_text(
            ask(&state, Some(&endpoint.token), call("browser_tabs", json!({})), cx).await,
        );
        assert!(error && text.contains("turned off"), "{text}");

        // The IDE tools' own switch still turns everything off.
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    content.browser.get_or_insert_default().agent_browser = Some(true);
                    content.terminal.get_or_insert_default().ide_tools = Some(false);
                });
            });
        });
        assert!(matches!(
            ask(&state, Some(&endpoint.token), list, cx).await,
            Reply::Forbidden(_)
        ));
    }
}
