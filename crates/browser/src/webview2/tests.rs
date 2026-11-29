//! Runs a real WebView2 (skipped when the runtime isn't installed) and talks
//! to its debugging port with a plain DevTools Protocol client.

use std::{
    io::{Read as _, Write as _},
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    time::{Duration, Instant},
};

use futures::channel::mpsc;
use windows::Win32::{
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
    UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
        TranslateMessage, WS_OVERLAPPEDWINDOW,
    },
};

use super::*;

/// Pumps window messages until `done` says so, for at most `timeout`.
fn pump_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if done() {
            return true;
        }
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

fn http_get(port: u16, path: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )?;
    // The server keeps the connection open: read the headers, then the body's length.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|length| length.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// The smallest WebSocket client the DevTools Protocol needs: text frames.
struct WebSocket(TcpStream);

impl WebSocket {
    fn connect(url: &str) -> std::io::Result<Self> {
        let rest = url.strip_prefix("ws://").expect("a ws:// url");
        let (host, path) = rest.split_once('/').expect("a path");
        let mut stream = TcpStream::connect(host)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(
            stream,
            "GET /{path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "handshake: {head}");
        Ok(Self(stream))
    }

    fn send(&mut self, text: &str) -> std::io::Result<()> {
        let payload = text.as_bytes();
        let mut frame = vec![0x81u8];
        match payload.len() {
            len if len < 126 => frame.push(0x80 | len as u8),
            len if len < 65536 => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        let mask = [1u8, 2, 3, 4];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.0.write_all(&frame)
    }

    fn receive(&mut self) -> std::io::Result<String> {
        let mut head = [0u8; 2];
        self.0.read_exact(&mut head)?;
        let mut len = (head[1] & 0x7f) as u64;
        if len == 126 {
            let mut bytes = [0u8; 2];
            self.0.read_exact(&mut bytes)?;
            len = u16::from_be_bytes(bytes) as u64;
        } else if len == 127 {
            let mut bytes = [0u8; 8];
            self.0.read_exact(&mut bytes)?;
            len = u64::from_be_bytes(bytes);
        }
        let mut payload = vec![0u8; len as usize];
        self.0.read_exact(&mut payload)?;
        Ok(String::from_utf8_lossy(&payload).into_owned())
    }

    /// Sends a command and returns its response, skipping events.
    fn call(&mut self, id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
        let message = serde_json::json!({ "id": id, "method": method, "params": params });
        self.send(&message.to_string()).unwrap();
        loop {
            let reply: serde_json::Value = serde_json::from_str(&self.receive().unwrap()).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }
}

/// This computer's address on its network, if it has one: what another
/// computer would connect to. No packet is sent.
fn lan_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(address) if !address.ip().is_loopback() => Some(*address.ip()),
        _ => None,
    }
}

fn start_host(
    config: &EnvironmentConfig,
) -> Option<(HWND, WebViewHost, mpsc::UnboundedReceiver<HostEvent>)> {
    start_host_as(config, Profile::User, None)
}

fn start_host_as(
    config: &EnvironmentConfig,
    profile: Profile,
    guard: Option<crate::host::NavigationGuard>,
) -> Option<(HWND, WebViewHost, mpsc::UnboundedReceiver<HostEvent>)> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok();
    }
    let parent = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("browser test"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            480,
            360,
            None,
            None,
            None,
            None,
        )
    }
    .ok()?;
    let (tx, mut rx) = mpsc::unbounded();
    let host = WebViewHost::new(
        parent,
        config,
        profile,
        Some("about:blank".to_string()),
        None,
        tx,
        Default::default(),
        guard,
    )
    .ok()?;
    // A web view with no size never loads anything.
    host.place(Some(Placement {
        rect: RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        },
        holes: Vec::new(),
    }));
    let mut ready = false;
    let mut loaded = false;
    let mut failed = None;
    pump_until(Duration::from_secs(60), || {
        while let Ok(event) = rx.try_recv() {
            match event {
                HostEvent::Ready => ready = true,
                HostEvent::Loading(false) => loaded = true,
                HostEvent::Failed(error) => failed = Some(error),
                _ => {}
            }
        }
        loaded || failed.is_some()
    });
    assert!(failed.is_none(), "web view failed: {failed:?}");
    assert!(ready && loaded, "web view did not start");
    Some((parent, host, rx))
}

/// With the debugging port on: it answers on 127.0.0.1 only, and a plain
/// DevTools client can read and drive the page Solo shows.
#[test]
fn debugging_port_is_local_and_drives_the_page() {
    if find_runtime().is_err() {
        eprintln!("SKIPPED: no WebView2 runtime is installed, so this test checked nothing");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let port = crate::agent_control::free_local_port().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: Some(port),
    };
    let Some((parent, host, mut events)) = start_host(&config) else {
        panic!("could not create the web view");
    };

    let mut version = String::new();
    pump_until(Duration::from_secs(20), || {
        version = http_get(port, "/json/version").unwrap_or_default();
        !version.is_empty()
    });
    let version: serde_json::Value = serde_json::from_str(&version).expect("/json/version");
    assert!(
        version["webSocketDebuggerUrl"]
            .as_str()
            .is_some_and(|url| url.starts_with(&format!("ws://127.0.0.1:{port}/"))),
        "{version}"
    );

    if let Some(address) = lan_address() {
        let reached =
            TcpStream::connect_timeout(&SocketAddr::from((address, port)), Duration::from_secs(2));
        assert!(reached.is_err(), "the port answers on {address}");
    }

    // The page Solo shows is a target; drive it.
    let list: serde_json::Value =
        serde_json::from_str(&http_get(port, "/json/list").unwrap()).unwrap();
    let page = list
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["type"] == "page")
        .expect("a page target")
        .clone();
    let page_url = page["webSocketDebuggerUrl"].as_str().unwrap().to_string();
    let page_url_again = page_url.clone();
    let worker = std::thread::spawn(move || {
        let mut socket = WebSocket::connect(&page_url).unwrap();
        let html = "<button id=b onclick=\"this.textContent='clicked'\">go</button><input id=i>";
        socket.call(
            1,
            "Runtime.evaluate",
            serde_json::json!({ "expression": format!("document.body.innerHTML = {html:?}") }),
        );
        socket.call(
            2,
            "Runtime.evaluate",
            serde_json::json!({ "expression": "document.getElementById('b').click(); document.getElementById('i').value = 'typed'; 1" }),
        );
        let result = socket.call(
            3,
            "Runtime.evaluate",
            serde_json::json!({ "expression": "document.getElementById('b').textContent + ' ' + document.getElementById('i').value", "returnByValue": true }),
        );
        let shot = socket.call(
            4,
            "Page.captureScreenshot",
            serde_json::json!({ "format": "png" }),
        );
        (
            result["result"]["result"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            shot["result"]["data"].as_str().map(str::len).unwrap_or(0),
        )
    });
    // The page's process runs on its own; this thread keeps the host's messages moving.
    pump_until(Duration::from_secs(30), || worker.is_finished());
    let (text, screenshot_len) = worker.join().unwrap();
    assert_eq!(text, "clicked typed");
    assert!(screenshot_len > 100);

    // A window the page opens (window.open, target=_blank) asks the host for
    // it; a second web view takes it over, as a new tab does. (A DevTools
    // client's Target.createTarget does not ask: WebView2 opens a window of
    // its own for it.)
    let worker = std::thread::spawn(move || {
        let mut socket = WebSocket::connect(&page_url_again).unwrap();
        socket.call(
            9,
            "Runtime.evaluate",
            serde_json::json!({ "expression": "window.open('about:blank#new') ? 1 : 0", "userGesture": true, "returnByValue": true }),
        )
    });
    let mut request = None;
    pump_until(Duration::from_secs(30), || {
        while let Ok(event) = events.try_recv() {
            if let HostEvent::NewWindow(new_window) = event {
                request = Some(new_window);
            }
        }
        request.is_some() || worker.is_finished()
    });
    let request = request.expect("the host was asked for a window");
    let (tx, mut second_events) = mpsc::unbounded();
    let second = WebViewHost::new(
        parent,
        &config,
        Profile::User,
        Some(request.url.clone()),
        Some(request),
        tx,
        Default::default(),
        None,
    )
    .unwrap();
    second.place(Some(Placement {
        rect: RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        },
        holes: Vec::new(),
    }));
    let mut second_ready = false;
    pump_until(Duration::from_secs(30), || {
        while let Ok(event) = second_events.try_recv() {
            if let HostEvent::Ready = event {
                second_ready = true;
            }
        }
        second_ready && worker.is_finished()
    });
    let opened = worker.join().unwrap();
    assert_eq!(
        opened["result"]["result"]["value"], 1,
        "window.open: {opened}"
    );
    let pages: serde_json::Value =
        serde_json::from_str(&http_get(port, "/json/list").unwrap()).unwrap();
    assert!(
        pages
            .as_array()
            .unwrap()
            .iter()
            .any(|target| target["url"] == "about:blank#new"),
        "{pages}"
    );
    drop(second);

    drop(host);
    unsafe { DestroyWindow(parent).ok() };
}

/// Without the setting there is no port: nothing listens for DevTools.
#[test]
fn no_debugging_port_by_default() {
    if find_runtime().is_err() {
        eprintln!("SKIPPED: no WebView2 runtime is installed, so this test checked nothing");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: None,
    };
    let Some((parent, host, _events)) = start_host(&config) else {
        panic!("could not create the web view");
    };
    assert!(
        !data
            .path()
            .join("EBWebView")
            .join("DevToolsActivePort")
            .exists()
    );
    drop(host);
    unsafe { DestroyWindow(parent).ok() };
}

/// Runs `expression` in the page and returns its string value.
fn evaluate_text(host: &WebViewHost, expression: &str) -> String {
    use std::{cell::RefCell, rc::Rc};
    let slot: Rc<RefCell<Option<Result<String>>>> = Rc::default();
    let answer = slot.clone();
    host.call_devtools(
        "Runtime.evaluate",
        &serde_json::json!({ "expression": expression, "returnByValue": true, "awaitPromise": true })
            .to_string(),
        Box::new(move |result| *answer.borrow_mut() = Some(result)),
    );
    pump_until(Duration::from_secs(20), || slot.borrow().is_some());
    let json = slot
        .borrow_mut()
        .take()
        .expect("the page answered")
        .expect("no error");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(value.get("exceptionDetails").is_none(), "{value}");
    value["result"]["value"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn load_page(host: &WebViewHost, events: &mut mpsc::UnboundedReceiver<HostEvent>, url: &str) {
    host.navigate(url);
    let (mut started, mut done) = (false, false);
    pump_until(Duration::from_secs(30), || {
        while let Ok(event) = events.try_recv() {
            match event {
                HostEvent::Loading(true) => started = true,
                HostEvent::Loading(false) if started => done = true,
                _ => {}
            }
        }
        done
    });
    assert!(done, "{url} did not load");
}

/// A web server on 127.0.0.1 for these tests: `/set` sets a cookie, `/read`
/// says which cookies the request carried, any other path answers with the
/// page in `page` (HTML). Returns its port.
fn start_test_server(page: &'static str) -> u16 {
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split(' ').nth(1))
                .unwrap_or("/")
                .to_string();
            let cookie = request
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .starts_with("cookie:")
                        .then(|| line["cookie:".len()..].trim().to_string())
                })
                .unwrap_or_else(|| "none".to_string());
            if path == "/redirect" {
                write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: http://external.test/r\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .ok();
                continue;
            }
            let (extra, body) = match path.as_str() {
                "/set" => (
                    "Set-Cookie: solo_test=person; Path=/; Max-Age=3600\r\n",
                    "set".to_string(),
                ),
                "/read" => ("", cookie),
                "/meta" => (
                    "",
                    "<meta http-equiv=refresh content=\"0;url=http://external.test/m\">waiting".to_string(),
                ),
                "/form" => (
                    "",
                    "<form method=post action=\"http://external.test/f\"><input name=a value=1></form><script>document.forms[0].submit()</script>".to_string(),
                ),
                _ => ("", page.to_string()),
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
                body.len()
            )
            .ok();
        }
    });
    port
}

/// A tab with the agents' profile has none of the person's cookies, and what
/// it stores stays out of the person's profile.
#[test]
fn agent_profile_has_its_own_browsing_data() {
    if find_runtime().is_err() {
        eprintln!("SKIPPED: no WebView2 runtime is installed, so this test checked nothing");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: None,
    };
    let port = start_test_server("<p>hi</p>");
    let Some((parent, person, mut person_events)) = start_host_as(&config, Profile::User, None) else {
        panic!("could not create the web view");
    };
    load_page(&person, &mut person_events, &format!("http://127.0.0.1:{port}/set"));
    load_page(&person, &mut person_events, &format!("http://127.0.0.1:{port}/read"));
    assert_eq!(
        evaluate_text(&person, "document.body.innerText"),
        "solo_test=person",
        "the person's tab keeps its cookie"
    );

    let (tx, mut agent_events) = mpsc::unbounded();
    let agent = WebViewHost::new(
        parent,
        &config,
        Profile::Agent,
        Some("about:blank".to_string()),
        None,
        tx,
        Default::default(),
        None,
    )
    .unwrap();
    agent.place(Some(Placement {
        rect: RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        },
        holes: Vec::new(),
    }));
    let (mut ready, mut loaded) = (false, false);
    pump_until(Duration::from_secs(60), || {
        while let Ok(event) = agent_events.try_recv() {
            match event {
                HostEvent::Ready => ready = true,
                HostEvent::Loading(false) => loaded = true,
                HostEvent::Failed(error) => panic!("the agents' web view failed: {error}"),
                _ => {}
            }
        }
        ready && loaded
    });
    assert!(ready && loaded);
    load_page(&agent, &mut agent_events, &format!("http://127.0.0.1:{port}/read"));
    assert_eq!(
        evaluate_text(&agent, "document.body.innerText"),
        "none",
        "the agents' tab carries none of the person's cookies"
    );
    // And what an agent's tab stores doesn't reach the person's.
    evaluate_text(&agent, "document.cookie = 'agent_only=1; path=/'; 'x'");
    load_page(&person, &mut person_events, &format!("http://127.0.0.1:{port}/read"));
    assert_eq!(
        evaluate_text(&person, "document.body.innerText"),
        "solo_test=person"
    );
    drop(agent);
    drop(person);
    unsafe { DestroyWindow(parent).ok() };
}

/// The console and network events a tab reports, which `PageLog` reads, and
/// the page helper the browser tools run, against a real page.
#[test]
fn page_events_and_helper_work_in_a_real_page() {
    if find_runtime().is_err() {
        eprintln!("SKIPPED: no WebView2 runtime is installed, so this test checked nothing");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: None,
    };
    let port = start_test_server(
        "<html><head><title>Todo</title></head><body><h1>Todo list</h1>\
         <label for=t>New task</label><input id=t placeholder='Add a task'>\
         <button id=b onclick=\"document.title='clicked'\">Add</button>\
         <div id=d style='cursor:pointer' onclick=\"document.title='div'\">Clear all</div>\
         <a href='/read'>Cookies</a><p style='display:none'>hidden text</p>\
         <select id=s><option value=a>Work</option><option value=b>Home</option></select>\
         <p>Three tasks left</p></body></html>",
    );
    let Some((parent, host, mut events)) = start_host_as(&config, Profile::Agent, None) else {
        panic!("could not create the web view");
    };
    let call = |method: &str| {
        host.call_devtools(method, "{}", Box::new(|result| {
            result.expect("enabled");
        }));
    };
    host.subscribe_devtools_events(crate::agent_browser::LOG_EVENTS);
    for domain in crate::agent_browser::LOG_DOMAINS {
        call(domain);
    }
    pump_until(Duration::from_millis(500), || false);
    load_page(&host, &mut events, &format!("http://127.0.0.1:{port}/page"));
    evaluate_text(
        &host,
        "console.error('boom', 42); console.warn('careful'); setTimeout(() => { throw new Error('later') }); 'x'",
    );
    evaluate_text(&host, "fetch('/ping').then(r => String(r.status))");
    pump_until(Duration::from_secs(2), || false);

    let mut log = crate::agent_browser::PageLog::default();
    while let Ok(event) = events.try_recv() {
        if let HostEvent::DevTools { name, params } = event {
            log.record(&name, &params);
        }
    }
    let console: Vec<_> = log.console().map(|entry| (entry.level.clone(), entry.text.clone())).collect();
    assert!(
        console.contains(&("error".to_string(), "boom 42".to_string())),
        "{console:?}"
    );
    assert!(console.iter().any(|(level, text)| level == "warning" && text == "careful"));
    assert!(
        console.iter().any(|(level, text)| level == "error" && text.contains("later")),
        "{console:?}"
    );
    let page_request = log
        .network()
        .find(|entry| entry.url.ends_with("/ping"))
        .expect("the page's request");
    assert_eq!(page_request.method, "GET");
    assert_eq!(page_request.status, Some(200));
    assert!(page_request.finished);
    assert!(log.network_idle(Duration::ZERO));

    let script = crate::agent_browser::PAGE_SCRIPT;
    let snapshot = evaluate_text(&host, &format!("{script}.snapshot({{maxChars:5000}})"));
    for expected in [
        "Page: Todo (http://127.0.0.1:",
        "# Todo list",
        "- textbox \"New task\" [ref=e1]",
        "- button \"Add\" [ref=e2]",
        "- clickable \"Clear all\" [ref=e3]",
        "- link \"Cookies\" [ref=e4] href=http://127.0.0.1:",
        "- combobox",
        "selected=\"Work\"",
        "Three tasks left",
    ] {
        assert!(snapshot.contains(expected), "{expected:?} is not in\n{snapshot}");
    }
    assert!(!snapshot.contains("hidden text"), "{snapshot}");

    // A click at the located point runs the button's handler, like a mouse.
    let point = evaluate_text(&host, &format!("JSON.stringify({script}.locate('e2'))"));
    let point: serde_json::Value = serde_json::from_str(&point).unwrap();
    for (kind, count) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 1)] {
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = done.clone();
        host.call_devtools(
            "Input.dispatchMouseEvent",
            &serde_json::json!({"type": kind, "x": point["x"], "y": point["y"], "button": "left", "clickCount": count}).to_string(),
            Box::new(move |result| {
                result.expect("dispatched");
                flag.set(true);
            }),
        );
        pump_until(Duration::from_secs(10), || done.get());
    }
    assert_eq!(evaluate_text(&host, "document.title"), "clicked");

    // Typing goes through the focused field.
    let prepared = evaluate_text(&host, &format!("JSON.stringify({script}.prepareText('e1', true))"));
    assert!(prepared.contains("text"), "{prepared}");
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = done.clone();
    host.call_devtools(
        "Input.insertText",
        r#"{"text":"buy milk"}"#,
        Box::new(move |result| {
            result.expect("typed");
            flag.set(true);
        }),
    );
    pump_until(Duration::from_secs(10), || done.get());
    assert_eq!(evaluate_text(&host, "document.getElementById('t').value"), "buy milk");

    let chosen = evaluate_text(&host, &format!("JSON.stringify({script}.choose('e5', 'Home'))"));
    assert!(chosen.contains("Home"), "{chosen}");
    assert_eq!(evaluate_text(&host, "document.getElementById('s').value"), "b");
    let stale = evaluate_text(&host, &format!("JSON.stringify({script}.locate('e99'))"));
    assert!(stale.contains("read the page again"), "{stale}");

    drop(host);
    unsafe { DestroyWindow(parent).ok() };
}

/// The navigation guard sees every page load, and a refusal cancels it: a
/// redirect, a meta refresh and a form submission to another website, and a
/// window the page opens. The page stays where it was.
#[test]
fn navigation_guard_cancels_loads_to_other_websites() {
    use std::{cell::RefCell, rc::Rc};
    if find_runtime().is_err() {
        eprintln!("SKIPPED: no WebView2 runtime is installed, so this test checked nothing");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: None,
    };
    let port = start_test_server("<p>home</p>");
    let seen: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
    let guard: crate::host::NavigationGuard = {
        let seen = seen.clone();
        Rc::new(move |url, user_initiated| {
            seen.borrow_mut().push((url.to_string(), user_initiated));
            !url.contains("external.test")
        })
    };
    let Some((parent, host, mut events)) = start_host_as(&config, Profile::User, Some(guard)) else {
        panic!("could not create the web view");
    };
    let wait_for_block = |events: &mut mpsc::UnboundedReceiver<HostEvent>| {
        let mut blocked = None;
        pump_until(Duration::from_secs(30), || {
            while let Ok(event) = events.try_recv() {
                if let HostEvent::NavigationBlocked(url) = event {
                    blocked = Some(url);
                }
            }
            blocked.is_some()
        });
        blocked
    };
    load_page(&host, &mut events, &format!("http://127.0.0.1:{port}/page"));
    for (path, target) in [
        ("/redirect", "external.test/r"),
        ("/meta", "external.test/m"),
        ("/form", "external.test/f"),
    ] {
        let local = format!("http://127.0.0.1:{port}{path}");
        host.navigate(&local);
        let blocked = wait_for_block(&mut events)
            .unwrap_or_else(|| panic!("{path}: the load to another website was not stopped"));
        assert!(blocked.contains(target), "{path}: {blocked}");
        // The page that tried it is still the one showing.
        pump_until(Duration::from_secs(2), || false);
        assert_eq!(
            evaluate_text(&host, "location.hostname"),
            "127.0.0.1",
            "{path}: the page left"
        );
    }
    assert!(
        seen.borrow()
            .iter()
            .any(|(url, user_initiated)| url.contains("external.test") && !user_initiated),
        "{:?}",
        seen.borrow()
    );

    // A window the page opens is reported with its address, for the owner to judge.
    // (The page waits for the host to answer, so the call is not waited for.)
    host.call_devtools(
        "Runtime.evaluate",
        r#"{"expression":"window.open('http://external.test/o') ? 1 : 0","userGesture":true}"#,
        Box::new(|_| {}),
    );
    let mut opened = None;
    pump_until(Duration::from_secs(30), || {
        while let Ok(event) = events.try_recv() {
            if let HostEvent::NewWindow(request) = event {
                opened = Some(request.url.clone());
                // Dropping it refuses the window.
            }
        }
        opened.is_some()
    });
    assert!(
        opened.is_some_and(|url| url.contains("external.test/o")),
        "the window was not reported"
    );
    drop(host);
    unsafe { DestroyWindow(parent).ok() };
}

/// The helper script runs in a world of its own: the page can't see what it
/// defines.
#[test]
fn helper_script_runs_in_an_isolated_world() {
    if find_runtime().is_err() {
        eprintln!("SKIPPED: no WebView2 runtime is installed, so this test checked nothing");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: None,
    };
    let port = start_test_server("<title>t</title><button>Add</button>");
    let Some((parent, host, mut events)) = start_host_as(&config, Profile::Agent, None) else {
        panic!("could not create the web view");
    };
    load_page(&host, &mut events, &format!("http://127.0.0.1:{port}/page"));
    let devtools = |method: &str, params: serde_json::Value| -> serde_json::Value {
        let slot: std::rc::Rc<std::cell::RefCell<Option<Result<String>>>> = Default::default();
        let answer = slot.clone();
        host.call_devtools(
            method,
            &params.to_string(),
            Box::new(move |result| *answer.borrow_mut() = Some(result)),
        );
        pump_until(Duration::from_secs(20), || slot.borrow().is_some());
        let json = slot.borrow_mut().take().expect("an answer").expect("no error");
        serde_json::from_str(&json).unwrap()
    };
    let tree = devtools("Page.getFrameTree", serde_json::json!({}));
    let frame = tree["frameTree"]["frame"]["id"].as_str().unwrap().to_string();
    let world = devtools(
        "Page.createIsolatedWorld",
        serde_json::json!({"frameId": frame, "worldName": "Solo agent tools", "grantUniveralAccess": false}),
    );
    let context = world["executionContextId"].as_i64().expect("a context");
    let expression = format!("{}.snapshot({{maxChars:2000}})", crate::agent_browser::PAGE_SCRIPT);
    let snapshot = devtools(
        "Runtime.evaluate",
        serde_json::json!({"expression": expression, "contextId": context, "returnByValue": true}),
    );
    assert!(
        snapshot["result"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("button \"Add\" [ref=e1]")),
        "{snapshot}"
    );
    // The page's own world has nothing of it.
    assert_eq!(evaluate_text(&host, "typeof window.__soloAgent"), "undefined");
    drop(host);
    unsafe { DestroyWindow(parent).ok() };
}

impl crate::screenshot::Devtools for WebViewHost {
    fn call(&self, method: &str, params_json: &str, callback: Box<dyn FnOnce(Result<String>)>) {
        self.call_devtools(method, params_json, callback);
    }
}

/// A web server on this computer for one page: `/` is a tall page that starts
/// a request answered with 500 and throws a TypeError a moment later, `/icon`
/// is what the browser asks for on its own, and everything else is missing.
fn serve_tall_page() -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).ok();
            stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
            let mut request = [0u8; 2048];
            let read = stream.read(&mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (status, content_type, body) = match path.as_str() {
                "/" => (
                    "200 OK",
                    "text/html",
                    "<!doctype html><title>tall</title><body style=\"margin:0\">\
                     <div style=\"height:6000px;background:#cde\">tall</div>\
                     <script>fetch('/api/todos');\
                     setTimeout(function () { var todos; todos.map(function (x) { return x; }); }, 100);\
                     </script>"
                        .to_string(),
                ),
                "/api/todos" => ("500 Internal Server Error", "text/plain", "broken".to_string()),
                _ => ("404 Not Found", "text/plain", "missing".to_string()),
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .ok();
        }
    });
    (port, stop)
}

/// In a real WebView2: a page that throws and has a request answered with
/// 500 shows up as two issues without a debugging port, going to another page
/// empties the log, and the three kinds of screenshot come out right for a
/// page much taller than the window.
#[test]
fn page_issues_and_screenshots_from_a_real_page() {
    use crate::{
        page_log::PageLog,
        screenshot::{CaptureMode, capture, decode_screenshot, png_size},
    };
    use solo_actions::agent_terminal::PageIssue;
    use std::{cell::RefCell, rc::Rc};

    if find_runtime().is_err() {
        eprintln!("no WebView2 runtime: skipped");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let config = EnvironmentConfig {
        user_data_dir: data.path().to_path_buf(),
        remote_debugging_port: None,
    };
    let (port, stop) = serve_tall_page();
    let Some((parent, host, mut events)) = start_host(&config) else {
        panic!("could not create the web view");
    };
    let host = Rc::new(host);

    let mut log = PageLog::default();
    let mut current = String::from("about:blank");
    let handle = |log: &mut PageLog, current: &mut String, event: HostEvent| match event {
        HostEvent::Navigating(url) => log.navigation_started(current, &url),
        HostEvent::ContentLoading => log.content_loading(),
        HostEvent::SourceChanged(url) => *current = url,
        HostEvent::DevTools { name, params } => {
            log.apply_event(&name, &params, "now");
        }
        _ => {}
    };

    host.navigate(&format!("http://127.0.0.1:{port}/"));
    pump_until(Duration::from_secs(60), || {
        while let Ok(event) = events.try_recv() {
            handle(&mut log, &mut current, event);
        }
        log.len() >= 2
    });
    // A moment more, in case something else is reported too.
    pump_until(Duration::from_millis(500), || {
        while let Ok(event) = events.try_recv() {
            handle(&mut log, &mut current, event);
        }
        false
    });
    let issues = log.to_page_issues();
    assert_eq!(issues.len(), 2, "{issues:#?}");
    assert!(
        issues.iter().any(|issue| matches!(
            issue,
            PageIssue::Console { message, location }
                if message == "TypeError: Cannot read properties of undefined (reading 'map')"
                    && location.as_deref().is_some_and(|location| location.ends_with(":1"))
        )),
        "{issues:#?}"
    );
    assert!(
        issues.contains(&PageIssue::Request {
            method: "GET".into(),
            path: "/api/todos".into(),
            status: "500".into(),
        }),
        "{issues:#?}"
    );

    let take = |mode: CaptureMode| {
        let done = Rc::new(RefCell::new(None));
        let sink = done.clone();
        capture(
            host.clone(),
            mode,
            Box::new(move |result| *sink.borrow_mut() = Some(result)),
        );
        pump_until(Duration::from_secs(60), || done.borrow().is_some());
        let json = done
            .borrow_mut()
            .take()
            .expect("the screenshot came back")
            .expect("the screenshot was taken");
        png_size(&decode_screenshot(&json).unwrap()).unwrap()
    };
    let (visible_width, visible_height) = take(CaptureMode::Visible);
    let (full_width, full_height) = take(CaptureMode::FullPage);
    assert!(visible_width > 0 && visible_height > 0);
    // The page without the scroll bar is a little narrower than the window.
    assert!(full_width > 0 && full_width <= visible_width);
    assert!(
        full_height >= 6000 && full_height > visible_height * 5,
        "visible {visible_width}x{visible_height}, whole page {full_width}x{full_height}"
    );

    // Another page: what was reported about this one is gone.
    host.navigate("about:blank");
    pump_until(Duration::from_secs(30), || {
        while let Ok(event) = events.try_recv() {
            handle(&mut log, &mut current, event);
        }
        log.is_empty()
    });
    assert!(log.is_empty(), "{:#?}", log.to_page_issues());

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(host);
    unsafe { DestroyWindow(parent).ok() };
}
