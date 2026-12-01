//! SOLO: development servers started in a terminal. A server counts when the
//! terminal printed a local address for it and a process under the terminal's
//! shell listens on that port: the output alone would report addresses a
//! program only mentions, and the port alone wouldn't say which terminal
//! started the server.

use std::{
    collections::{HashMap, HashSet},
    io::{Read as _, Write as _},
    net::{SocketAddr, TcpStream},
    sync::LazyLock,
    time::{Duration, Instant},
};

use gpui::{Context, Task};
use regex::Regex;
use settings::{RegisterSetting, Settings};

use crate::{Event, Terminal};

/// What Solo does when a development server starts in a terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevServerPreview {
    #[default]
    Button,
    AutoOpen,
    Off,
}

#[derive(Clone, Copy, Debug, RegisterSetting)]
pub struct DevServerPreviewSettings {
    pub mode: DevServerPreview,
}

impl Settings for DevServerPreviewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let mode = content
            .browser
            .as_ref()
            .and_then(|browser| browser.dev_server_preview)
            .unwrap_or_default();
        Self {
            mode: match mode {
                settings::BrowserDevServerPreview::Button => DevServerPreview::Button,
                settings::BrowserDevServerPreview::AutoOpen => DevServerPreview::AutoOpen,
                settings::BrowserDevServerPreview::Off => DevServerPreview::Off,
            },
        }
    }
}

/// Whether the setting says to do nothing about dev servers. Terminals can
/// run without settings (in tests), and then look as the default says.
fn dev_servers_off(cx: &gpui::App) -> bool {
    DevServerPreviewSettings::try_get(cx)
        .is_some_and(|settings| settings.mode == DevServerPreview::Off)
}

/// How often a terminal's processes are asked for the ports they listen on.
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How soon after output the screen is read for addresses again.
const SCAN_INTERVAL: Duration = Duration::from_millis(500);

/// How many of the last lines of the screen and the scrollback are read.
const SCAN_LINES: usize = 60;

/// How long a port named in the output may go without anything listening
/// on it before it's forgotten: servers print their address once they
/// listen, but a program may also just mention one.
const UNCONFIRMED_GRACE: Duration = Duration::from_secs(60);

/// How many looks in a row a server that was listening may be found not to
/// before it counts as stopped: a restart closes the port for a moment.
const MAX_MISSES: u8 = 3;

/// Ports of debuggers, which print local addresses and listen but serve no
/// page: Node's inspector, Chrome's remote debugging.
const DEBUG_PORTS: [u16; 4] = [9229, 9230, 9222, 5858];

const LOCAL_HOST: &str = r"(?:localhost|127(?:\.\d{1,3}){3}|0\.0\.0\.0|\[::1?\]|[\w-]+\.localhost)";

/// `http://localhost:5173/base/`, `http://127.0.0.1:8000`, `https://[::1]:3000`.
static URL_ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)\b(https?)://({LOCAL_HOST}):(\d{{1,5}})\b(/[^\s"'<>`)\]]*)?"#
    ))
    .expect("valid regex")
});

/// `listening on 127.0.0.1:3000`, `listening on :3000`, `ready on port 3000`,
/// `Serving HTTP on 0.0.0.0 port 8000`.
static LISTEN_PORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?:listening|listen|serving|ready|running|started|available)\b.{{0,40}}?\b(?:on|at)\s+(?:(?:https?://)?(?:{LOCAL_HOST}|\*)?\s*:\s*|(?:(?:{LOCAL_HOST}|::1?|\*)\s+)?port\s+)(\d{{1,5}})\b"
    ))
    .expect("valid regex")
});

/// A development server: where its page is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevServer {
    pub port: u16,
    /// `http` or `https`, as the output printed it.
    pub scheme: &'static str,
    /// The host as printed, `localhost` for an address that only says where
    /// the server listens (`0.0.0.0`, `[::]`).
    pub host: String,
    /// Starts with `/`: the base path of the page the output printed.
    pub path: String,
}

impl DevServer {
    pub fn url(&self) -> String {
        format!("{}://{}:{}{}", self.scheme, self.host, self.port, self.path)
    }

    /// `localhost:5173`
    pub fn label(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// The scheme, host and port, with `localhost`, `127.0.0.1` and `[::1]`
    /// one host: what tells that two addresses are the same server.
    pub fn origin(&self) -> String {
        let host = if is_loopback_host(&self.host) {
            "localhost"
        } else {
            self.host.as_str()
        };
        format!("{}://{}:{}", self.scheme, host, self.port)
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host.starts_with("127.") || host == "[::1]"
}

/// The local addresses `line` names, in order, one for each port.
pub fn local_addresses_in(line: &str) -> Vec<DevServer> {
    // (position, from a URL, server)
    let mut found: Vec<(usize, bool, DevServer)> = Vec::new();
    for captures in URL_ADDRESS.captures_iter(line) {
        let (Some(whole), Some(scheme), Some(host), Some(port)) = (
            captures.get(0),
            captures.get(1),
            captures.get(2),
            captures.get(3),
        ) else {
            continue;
        };
        let Ok(port) = port.as_str().parse::<u16>() else {
            continue;
        };
        let path = captures
            .get(4)
            .map(|path| {
                path.as_str()
                    .trim_end_matches(['.', ',', ';', ':', '!'])
                    .to_string()
            })
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "/".to_string());
        let host = host.as_str().to_ascii_lowercase();
        let host = match host.as_str() {
            "0.0.0.0" | "[::]" => "localhost".to_string(),
            _ => host,
        };
        found.push((
            whole.start(),
            true,
            DevServer {
                port,
                scheme: if scheme.as_str().eq_ignore_ascii_case("https") {
                    "https"
                } else {
                    "http"
                },
                host,
                path,
            },
        ));
    }
    for captures in LISTEN_PORT.captures_iter(line) {
        let Some(port) = captures.get(1) else {
            continue;
        };
        if let Ok(number) = port.as_str().parse::<u16>() {
            found.push((
                port.start(),
                false,
                DevServer {
                    port: number,
                    scheme: "http",
                    host: "localhost".to_string(),
                    path: "/".to_string(),
                },
            ));
        }
    }
    found.sort_by_key(|(position, _, _)| *position);
    let mut servers: Vec<(bool, DevServer)> = Vec::new();
    for (_, from_url, server) in found {
        if server.port == 0 || DEBUG_PORTS.contains(&server.port) {
            continue;
        }
        match servers
            .iter_mut()
            .find(|(_, known)| known.port == server.port)
        {
            // The URL knows more than "listening on".
            Some(known) if from_url && !known.0 => *known = (from_url, server),
            Some(_) => {}
            None => servers.push((from_url, server)),
        }
    }
    servers.into_iter().map(|(_, server)| server).collect()
}

struct Candidate {
    server: DevServer,
    since: Instant,
    confirmed: bool,
    /// How many looks in a row found nothing listening, once confirmed.
    misses: u8,
}

/// The local addresses a terminal's output named, and which of them
/// something under the terminal listens on.
#[derive(Default)]
pub struct DevServers {
    /// How often each line was on the screen at the last look, so only
    /// lines printed since count as output.
    seen_lines: HashMap<String, usize>,
    /// In the order they were first printed.
    candidates: Vec<Candidate>,
    active: Vec<DevServer>,
}

impl DevServers {
    /// Takes the lines now on the screen, and returns whether they named an
    /// address in lines that weren't there at the last look.
    pub fn observe(&mut self, lines: &[String], now: Instant) -> bool {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut named = false;
        for line in lines {
            let count = counts.entry(line.clone()).or_default();
            *count += 1;
            let before = self.seen_lines.get(line).copied().unwrap_or(0);
            if *count <= before {
                continue;
            }
            for server in local_addresses_in(line) {
                named = true;
                match self
                    .candidates
                    .iter_mut()
                    .find(|candidate| candidate.server.port == server.port)
                {
                    // The page it printed last (a restart may print another
                    // base path), in the place the first one had.
                    Some(candidate) => candidate.server = server,
                    None => self.candidates.push(Candidate {
                        server,
                        since: now,
                        confirmed: false,
                        misses: 0,
                    }),
                }
            }
        }
        self.seen_lines = counts;
        named
    }

    /// Takes the ports something under the terminal listens on, and the
    /// ports that turned out not to serve web pages, and returns the
    /// servers that just started to count.
    pub fn apply_listening(
        &mut self,
        listening: &HashSet<u16>,
        rejected: &HashSet<u16>,
        now: Instant,
    ) -> Vec<DevServer> {
        self.candidates.retain_mut(|candidate| {
            let port = candidate.server.port;
            if rejected.contains(&port) {
                false
            } else if listening.contains(&port) {
                candidate.confirmed = true;
                candidate.misses = 0;
                true
            } else if candidate.confirmed {
                candidate.misses += 1;
                candidate.misses < MAX_MISSES
            } else {
                now.saturating_duration_since(candidate.since) < UNCONFIRMED_GRACE
            }
        });
        let active: Vec<DevServer> = self
            .candidates
            .iter()
            .filter(|candidate| candidate.confirmed)
            .map(|candidate| candidate.server.clone())
            .collect();
        let started = active
            .iter()
            .filter(|server| !self.active.iter().any(|known| known.port == server.port))
            .cloned()
            .collect();
        self.active = active;
        started
    }

    /// The ports of addresses not yet known to serve web pages, which are
    /// asked once they listen.
    pub fn unconfirmed_http_ports(&self) -> Vec<u16> {
        self.candidates
            .iter()
            .filter(|candidate| !candidate.confirmed && candidate.server.scheme == "http")
            .map(|candidate| candidate.server.port)
            .collect()
    }

    /// The servers that count, the one printed last at the end.
    pub fn active(&self) -> &[DevServer] {
        &self.active
    }

    /// Whether there is nothing left to look for.
    pub fn is_idle(&self) -> bool {
        self.candidates.is_empty()
    }

    pub fn clear(&mut self) {
        self.candidates.clear();
        self.active.clear();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_active_for_test(&mut self, servers: Vec<DevServer>) {
        self.active = servers;
    }
}

/// Whether what listens on `port` answers a web request as a web server
/// does. Programs that listen but speak something else (gRPC, a database)
/// answer with other bytes. Anything unclear counts as a web server: a
/// server still starting up mustn't lose its button.
pub fn speaks_http(port: u16) -> bool {
    const TIMEOUT: Duration = Duration::from_millis(300);
    let addresses = [
        SocketAddr::from(([127, 0, 0, 1], port)),
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
    ];
    let Some(mut stream) = addresses
        .iter()
        .find_map(|address| TcpStream::connect_timeout(address, TIMEOUT).ok())
    else {
        return true;
    };
    stream.set_read_timeout(Some(TIMEOUT)).ok();
    stream.set_write_timeout(Some(TIMEOUT)).ok();
    if stream
        .write_all(b"HEAD / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return true;
    }
    let mut head = [0u8; 5];
    match stream.read(&mut head) {
        Ok(read) if read > 0 => b"HTTP/".starts_with(&head[..read]),
        _ => true,
    }
}

/// `root` and every process started under it, however deep.
pub fn process_tree(root: u32) -> HashSet<u32> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let processes: Vec<(u32, u32, u64)> = system
        .processes()
        .values()
        .filter_map(|process| {
            Some((
                process.pid().as_u32(),
                process.parent()?.as_u32(),
                process.start_time(),
            ))
        })
        .collect();
    descendants_of(root, &processes)
}

/// `(pid, parent pid, start time)` of the processes. A process only counts
/// as its parent's child when the parent started first: a pid is reused
/// once its process ended, and its old children then name a new parent.
fn descendants_of(root: u32, processes: &[(u32, u32, u64)]) -> HashSet<u32> {
    let started: HashMap<u32, u64> = processes
        .iter()
        .map(|(pid, _, start)| (*pid, *start))
        .collect();
    let mut tree = HashSet::from([root]);
    loop {
        let before = tree.len();
        for (pid, parent, start) in processes {
            if tree.contains(parent) && !tree.contains(pid) {
                let parent_start = started.get(parent).copied().unwrap_or(0);
                if parent_start == 0 || *start == 0 || parent_start <= *start {
                    tree.insert(*pid);
                }
            }
        }
        if tree.len() == before {
            return tree;
        }
    }
}

/// The TCP ports processes among `pids` listen on.
#[cfg(windows)]
pub fn listening_ports(pids: &HashSet<u32>) -> HashSet<u16> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
    };

    // Rows of MIB_TCPTABLE_OWNER_PID and MIB_TCP6TABLE_OWNER_PID, read by
    // offset: (family, row size, offset of the port, offset of the pid).
    const TABLES: [(u32, usize, usize, usize); 2] = [(2, 24, 8, 20), (23, 56, 20, 52)];
    const INSUFFICIENT_BUFFER: u32 = 122;

    let mut ports = HashSet::new();
    for (family, row_size, port_offset, pid_offset) in TABLES {
        let mut buffer = vec![0u8; 16 * 1024];
        let mut size = buffer.len() as u32;
        let mut result = INSUFFICIENT_BUFFER;
        // The table can grow between asking for its size and reading it.
        for _ in 0..4 {
            result = unsafe {
                GetExtendedTcpTable(
                    Some(buffer.as_mut_ptr().cast()),
                    &mut size,
                    false,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if result != INSUFFICIENT_BUFFER {
                break;
            }
            buffer.resize(size as usize + 4096, 0);
            size = buffer.len() as u32;
        }
        if result != 0 {
            log::debug!("reading the TCP table (family {family}) failed with {result}");
            continue;
        }
        let read = |offset: usize| -> Option<u32> {
            let bytes = buffer.get(offset..offset + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?))
        };
        let Some(rows) = read(0) else {
            continue;
        };
        for row in 0..rows as usize {
            let start = 4 + row * row_size;
            let (Some(pid), Some(port)) = (read(start + pid_offset), read(start + port_offset))
            else {
                break;
            };
            if pids.contains(&pid) {
                // The port is in network byte order, in the low 16 bits.
                ports.insert(u16::from_be(port as u16));
            }
        }
    }
    ports
}

#[cfg(not(windows))]
pub fn listening_ports(_pids: &HashSet<u32>) -> HashSet<u16> {
    HashSet::new()
}

impl Terminal {
    /// The development servers started in this terminal, the one printed
    /// last at the end.
    pub fn dev_servers(&self) -> &[DevServer] {
        self.dev_servers.active()
    }

    /// Makes this the terminal `terminal_id`, titled `title`, where `servers`
    /// were found running.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_dev_servers_for_test(
        &mut self,
        terminal_id: &str,
        title: &str,
        servers: Vec<DevServer>,
        cx: &mut Context<Self>,
    ) {
        self.shell_integration = crate::shell_integration::ShellIntegration::default()
            .with_terminal_id(Some(terminal_id.to_string()));
        self.title_override = Some(title.to_string());
        self.dev_servers.set_active_for_test(servers);
        cx.notify();
    }

    /// As if the shell reported that `command` started in this terminal and
    /// still runs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn start_command_for_test(&mut self, command: &str, cx: &mut Context<Self>) {
        self.shell_integration.start_command_for_test(command);
        cx.notify();
    }

    /// Whether the page of `server` may be opened by itself: not for a
    /// terminal connected again to a host an earlier Solo left running (its
    /// screen is replayed, and the server may be one the user already has
    /// open), and not twice for the same address in one terminal.
    pub fn dev_server_may_auto_open(&self, server: &DevServer) -> bool {
        let replaying = self
            .replaying_until
            .is_some_and(|until| Instant::now() < until);
        !self.reconnected_to_host
            && !replaying
            && !self.dev_server_auto_opened.contains(&server.origin())
    }

    /// Whether the page of the server at `origin` was opened by itself.
    pub fn dev_server_was_auto_opened(&self, origin: &str) -> bool {
        self.dev_server_auto_opened.contains(origin)
    }

    pub fn mark_dev_server_auto_opened(&mut self, origin: String, cx: &mut Context<Self>) {
        if self.dev_server_auto_opened.insert(origin) {
            cx.notify();
        }
    }

    /// Makes the terminal look for servers under this process, as a
    /// terminal without a program of its own can't.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_dev_server_pid_for_test(&mut self, pid: u32) {
        self.dev_server_test_pid = Some(pid);
    }

    fn dev_server_root_pid(&self) -> Option<u32> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(pid) = self.dev_server_test_pid {
            return Some(pid);
        }
        self.pid().map(|pid| pid.as_u32())
    }

    /// Reads the screen for new local addresses after output, at most twice
    /// a second.
    pub(crate) fn scan_for_dev_servers(&mut self, cx: &mut Context<Self>) {
        if self.dev_server_root_pid().is_none() {
            return;
        }
        if dev_servers_off(cx) {
            if !self.dev_servers.is_idle() {
                self.forget_dev_servers(cx);
            }
            return;
        }
        let recently = self
            .dev_server_scanned_at
            .is_some_and(|at| at.elapsed() < SCAN_INTERVAL);
        if !recently {
            self.scan_for_dev_servers_now(cx);
        } else if self.dev_server_scan_later.is_none() {
            // The last output of a burst is what names the address.
            self.dev_server_scan_later = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SCAN_INTERVAL).await;
                this.update(cx, |this, cx| {
                    this.dev_server_scan_later = None;
                    this.scan_for_dev_servers_now(cx);
                })
                .ok();
            }));
        }
    }

    fn scan_for_dev_servers_now(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.dev_server_scanned_at = Some(now);
        let lines = {
            let term = self.term.lock_unfair();
            crate::alacritty::last_non_empty_lines(&term, SCAN_LINES)
        };
        if self.dev_servers.observe(&lines, now) {
            self.poll_dev_server_ports(cx);
        }
    }

    fn poll_dev_server_ports(&mut self, cx: &mut Context<Self>) {
        if self.dev_server_polling {
            return;
        }
        self.dev_server_polling = true;
        self.dev_server_poll = cx.spawn(async move |this, cx| {
            loop {
                let Ok((root, to_probe)) = this.read_with(cx, |this, _| {
                    (
                        this.dev_server_root_pid(),
                        this.dev_servers.unconfirmed_http_ports(),
                    )
                }) else {
                    return;
                };
                let (listening, rejected) = match root {
                    Some(root) => {
                        cx.background_executor()
                            .spawn(async move {
                                let listening = listening_ports(&process_tree(root));
                                let rejected: HashSet<u16> = to_probe
                                    .into_iter()
                                    .filter(|port| listening.contains(port) && !speaks_http(*port))
                                    .collect();
                                (listening, rejected)
                            })
                            .await
                    }
                    None => Default::default(),
                };
                let keep_going = this
                    .update(cx, |this, cx| {
                        this.apply_dev_server_ports(&listening, &rejected, cx)
                    })
                    .unwrap_or(false);
                if !keep_going {
                    return;
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        });
    }

    /// Returns whether to look again.
    fn apply_dev_server_ports(
        &mut self,
        listening: &HashSet<u16>,
        rejected: &HashSet<u16>,
        cx: &mut Context<Self>,
    ) -> bool {
        if dev_servers_off(cx) {
            self.forget_dev_servers(cx);
            return false;
        }
        let before = self.dev_servers.active().to_vec();
        let started = self
            .dev_servers
            .apply_listening(listening, rejected, Instant::now());
        for server in started {
            cx.emit(Event::DevServerStarted(server));
        }
        if self.dev_servers.active() != before {
            cx.notify();
        }
        let keep_going = !self.dev_servers.is_idle();
        if !keep_going {
            self.dev_server_polling = false;
        }
        keep_going
    }

    /// Forgets the servers: the terminal's program ended.
    pub(crate) fn forget_dev_servers(&mut self, cx: &mut Context<Self>) {
        if !self.dev_servers.active().is_empty() {
            cx.notify();
        }
        self.dev_servers.clear();
        self.dev_server_polling = false;
        self.dev_server_poll = Task::ready(());
        self.dev_server_scan_later = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ports(line: &str) -> Vec<u16> {
        local_addresses_in(line)
            .iter()
            .map(|server| server.port)
            .collect()
    }

    #[test]
    fn test_common_dev_server_output() {
        let cases: &[(&str, &[u16])] = &[
            // Vite
            ("  ➜  Local:   http://localhost:5173/", &[5173]),
            ("  ➜  Network: use --host to expose", &[]),
            ("  ➜  Network: http://192.168.1.20:5173/", &[]),
            // Next.js
            ("   - Local:        http://localhost:3000", &[3000]),
            (" ✓ Ready in 2.1s", &[]),
            (
                "   ▲ Next.js 15.0.0 - Local: http://127.0.0.1:3001",
                &[3001],
            ),
            (
                "ready - started server on 0.0.0.0:3000, url: http://localhost:3000",
                &[3000],
            ),
            // webpack-dev-server
            ("<i> [webpack-dev-server] Project is running at:", &[]),
            (
                "<i> [webpack-dev-server] Loopback: http://localhost:8080/, http://[::1]:8080/",
                &[8080],
            ),
            // python -m http.server
            (
                "Serving HTTP on 0.0.0.0 port 8000 (http://0.0.0.0:8000/) ...",
                &[8000],
            ),
            (
                "Serving HTTP on :: port 8000 (http://[::]:8000/) ...",
                &[8000],
            ),
            // cargo axum example
            (
                "2024-01-01T00:00:00Z  INFO axum: listening on 127.0.0.1:3000",
                &[3000],
            ),
            ("listening on 0.0.0.0:4000", &[4000]),
            ("Server listening on :3000", &[3000]),
            ("Local: http://app.localhost:4321/", &[4321]),
            ("running at https://localhost:8443", &[8443]),
            // not servers
            ("see https://example.com:8080/docs", &[]),
            ("Running on 1000 files", &[]),
            ("listening on 70000", &[]),
            ("http://localhost/", &[]),
            ("http://localhost:0/", &[]),
            // debuggers listen too, and serve no page
            ("Debugger listening on ws://127.0.0.1:9229/abc", &[]),
            ("Listening on port 9229", &[]),
            ("DevTools listening on http://127.0.0.1:9222/devtools", &[]),
        ];
        for (line, expected) in cases {
            assert_eq!(&ports(line), expected, "{line}");
        }
    }

    #[test]
    fn test_ports_in_the_order_they_are_printed() {
        assert_eq!(
            ports(
                "Local: http://localhost:5173/ and http://localhost:4000/ and http://localhost:5173/"
            ),
            vec![5173, 4000]
        );
    }

    #[test]
    fn test_the_page_keeps_the_scheme_and_the_base_path_of_the_output() {
        let url = |line: &str| local_addresses_in(line)[0].url();
        assert_eq!(
            url("  ➜  Local:   http://localhost:5173/"),
            "http://localhost:5173/"
        );
        assert_eq!(
            url("  ➜  Local:   http://localhost:5173/my-app/"),
            "http://localhost:5173/my-app/"
        );
        assert_eq!(
            url("Local: https://localhost:5173/base/index.html."),
            "https://localhost:5173/base/index.html"
        );
        assert_eq!(
            url("Local: http://127.0.0.1:3001"),
            "http://127.0.0.1:3001/"
        );
        assert_eq!(url("listening on :3000"), "http://localhost:3000/");
        assert_eq!(
            url("Serving HTTP on 0.0.0.0 port 8000 (http://0.0.0.0:8000/) ..."),
            "http://localhost:8000/"
        );
        // The URL knows more than "listening on".
        assert_eq!(
            url("listening on :3000, open https://localhost:3000/app"),
            "https://localhost:3000/app"
        );
    }

    #[test]
    fn test_the_origin_is_one_for_every_spelling_of_the_machine() {
        let origin = |line: &str| local_addresses_in(line)[0].origin();
        assert_eq!(origin("http://127.0.0.1:5173/a"), "http://localhost:5173");
        assert_eq!(origin("http://[::1]:5173/"), "http://localhost:5173");
        assert_eq!(origin("http://localhost:5173/b"), "http://localhost:5173");
        assert_eq!(origin("https://localhost:5173/"), "https://localhost:5173");
    }

    #[test]
    fn test_descendants_of_walks_the_tree() {
        let processes = [
            (1, 0, 90),
            (2, 1, 100),
            (3, 2, 110),
            (4, 3, 120),
            (5, 9, 100),
            (6, 5, 100),
        ];
        assert_eq!(descendants_of(1, &processes), HashSet::from([1, 2, 3, 4]));
        assert_eq!(descendants_of(7, &processes), HashSet::from([7]));
    }

    #[test]
    fn test_a_reused_pid_does_not_pull_in_the_old_children() {
        // Process 1 ended and its pid went to a newer process (started at
        // 500); 2 and 3 were started by the old one, before that.
        let tree = descendants_of(1, &[(1, 0, 500), (2, 1, 100), (3, 2, 110), (7, 1, 600)]);
        assert_eq!(tree, HashSet::from([1, 7]));
    }

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|line| line.to_string()).collect()
    }

    fn set(ports: &[u16]) -> HashSet<u16> {
        ports.iter().copied().collect()
    }

    fn active_ports(servers: &DevServers) -> Vec<u16> {
        servers.active().iter().map(|server| server.port).collect()
    }

    #[test]
    fn test_a_port_counts_when_something_listens_on_it() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        assert!(servers.observe(&lines(&["Local: http://localhost:5173/"]), now));
        assert!(servers.active().is_empty());

        let started = servers.apply_listening(&set(&[]), &set(&[]), now);
        assert!(started.is_empty());
        assert!(servers.active().is_empty());

        let started = servers.apply_listening(&set(&[5173, 22]), &set(&[]), now);
        assert_eq!(
            started.iter().map(|server| server.port).collect::<Vec<_>>(),
            vec![5173]
        );
        assert_eq!(active_ports(&servers), [5173]);

        let started = servers.apply_listening(&set(&[5173]), &set(&[]), now);
        assert!(started.is_empty());
    }

    #[test]
    fn test_a_server_stops_counting_after_several_looks_without_its_port() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        servers.observe(&lines(&["Local: http://localhost:5173/"]), now);
        servers.apply_listening(&set(&[5173]), &set(&[]), now);
        // A restart closes the port for a moment.
        servers.apply_listening(&set(&[]), &set(&[]), now);
        servers.apply_listening(&set(&[]), &set(&[]), now);
        assert_eq!(active_ports(&servers), [5173]);
        servers.apply_listening(&set(&[5173]), &set(&[]), now);
        servers.apply_listening(&set(&[]), &set(&[]), now);
        servers.apply_listening(&set(&[]), &set(&[]), now);
        assert_eq!(active_ports(&servers), [5173]);
        // The third in a row.
        servers.apply_listening(&set(&[]), &set(&[]), now);
        assert!(servers.active().is_empty());
        assert!(servers.is_idle());
    }

    #[test]
    fn test_a_restart_in_between_does_not_start_the_server_again() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        servers.observe(&lines(&["Local: http://localhost:5173/"]), now);
        assert_eq!(
            servers.apply_listening(&set(&[5173]), &set(&[]), now).len(),
            1
        );
        servers.apply_listening(&set(&[]), &set(&[]), now);
        assert!(
            servers
                .apply_listening(&set(&[5173]), &set(&[]), now)
                .is_empty()
        );
    }

    #[test]
    fn test_a_port_only_mentioned_is_forgotten() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        servers.observe(&lines(&["try http://localhost:3000 later"]), now);
        servers.apply_listening(&set(&[]), &set(&[]), now + Duration::from_secs(30));
        assert!(!servers.is_idle());
        servers.apply_listening(&set(&[]), &set(&[]), now + Duration::from_secs(61));
        assert!(servers.is_idle());
    }

    #[test]
    fn test_a_port_that_does_not_serve_web_pages_is_dropped() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        servers.observe(&lines(&["listening on 127.0.0.1:50051"]), now);
        assert_eq!(servers.unconfirmed_http_ports(), vec![50051]);
        servers.apply_listening(&set(&[50051]), &set(&[50051]), now);
        assert!(servers.active().is_empty());
        assert!(servers.is_idle());
    }

    #[test]
    fn test_servers_stay_in_the_order_they_were_first_printed() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        servers.observe(
            &lines(&[
                "Local: http://localhost:3000/",
                "Local: http://localhost:3001/",
            ]),
            now,
        );
        servers.apply_listening(&set(&[3000, 3001]), &set(&[]), now);
        assert_eq!(active_ports(&servers), [3000, 3001]);
        // The screen was cleared and drawn again, or the first printed again
        // after a restart: its place stays.
        servers.observe(
            &lines(&[
                "Local: http://localhost:3001/",
                "Local: http://localhost:3000/",
                "Local: http://localhost:3000/",
            ]),
            now,
        );
        servers.apply_listening(&set(&[3000, 3001]), &set(&[]), now);
        assert_eq!(active_ports(&servers), [3000, 3001]);
    }

    #[test]
    fn test_a_restart_that_prints_another_base_path_updates_the_page() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        servers.observe(&lines(&["Local: http://localhost:5173/"]), now);
        servers.apply_listening(&set(&[5173]), &set(&[]), now);
        servers.observe(
            &lines(&[
                "Local: http://localhost:5173/",
                "Local: http://localhost:5173/v2/",
            ]),
            now,
        );
        servers.apply_listening(&set(&[5173]), &set(&[]), now);
        assert_eq!(servers.active()[0].url(), "http://localhost:5173/v2/");
    }

    #[test]
    fn test_lines_already_seen_are_not_output_again() {
        let now = Instant::now();
        let mut servers = DevServers::default();
        let screen = lines(&["Local: http://localhost:5173/"]);
        assert!(servers.observe(&screen, now));
        servers.apply_listening(&set(&[5173]), &set(&[]), now);
        for _ in 0..MAX_MISSES {
            servers.apply_listening(&set(&[]), &set(&[]), now);
        }
        assert!(servers.is_idle());
        // The stopped server's line is still on the screen.
        assert!(!servers.observe(&screen, now));
        assert!(servers.is_idle());
        // The server starts again and prints it again.
        let screen = lines(&[
            "Local: http://localhost:5173/",
            "Local: http://localhost:5173/",
        ]);
        assert!(servers.observe(&screen, now));
    }

    fn answer_once(reply: &'static [u8]) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 256];
                let _request_length = stream.read(&mut request);
                stream.write_all(reply).ok();
                // Gives the client time to read before the socket closes.
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        port
    }

    #[test]
    fn test_a_web_server_answers_with_http() {
        assert!(speaks_http(answer_once(b"HTTP/1.1 200 OK\r\n\r\n")));
    }

    #[test]
    fn test_other_protocols_answer_with_other_bytes() {
        // An HTTP/2 SETTINGS frame, as gRPC servers answer.
        assert!(!speaks_http(answer_once(
            b"\x00\x00\x00\x04\x00\x00\x00\x00\x00"
        )));
    }

    #[test]
    fn test_a_server_that_does_not_answer_counts_as_a_web_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        assert!(speaks_http(port));
    }

    #[cfg(windows)]
    #[test]
    fn test_listening_ports_are_those_of_the_given_processes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let listener6 = std::net::TcpListener::bind("[::1]:0").ok();

        let own = HashSet::from([std::process::id()]);
        let ports = listening_ports(&own);
        assert!(ports.contains(&port));
        if let Some(listener6) = &listener6 {
            let port6 = listener6.local_addr().expect("address").port();
            assert!(ports.contains(&port6));
        }

        let others = HashSet::from([std::process::id().wrapping_add(1_000_000)]);
        assert!(!listening_ports(&others).contains(&port));

        drop(listener);
        assert!(!listening_ports(&own).contains(&port));
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test starting a process")]
    fn test_process_tree_has_the_children_of_a_process() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "20", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("start ping");
        let tree = process_tree(std::process::id());
        let found = tree.contains(&child.id());
        child.kill().ok();
        child.wait().ok();
        assert!(found);
        assert!(tree.contains(&std::process::id()));
    }
}
