//! What went wrong in a page: console errors, uncaught exceptions and failed
//! network requests, read from the DevTools Protocol events the web view
//! reports. Kept per tab, the last [`MAX_ISSUES`] of them, and emptied when the
//! tab loads another page.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;
use solo_actions::agent_terminal::PageIssue;

/// Issues kept per tab; older ones are dropped.
pub const MAX_ISSUES: usize = 50;

/// Requests waiting for their response are remembered to name and time it;
/// a page that starts thousands of them without an answer must not grow this.
const MAX_PENDING_REQUESTS: usize = 500;

/// A message, a script address or a status is cut to this many characters: a
/// page can report anything, at any length, and it ends up in an agent's prompt.
pub const MAX_TEXT_CHARS: usize = 500;

/// Request paths are cut to this many characters.
pub const MAX_PATH_CHARS: usize = 200;

/// The DevTools Protocol events the log reads. The web view subscribes to
/// these, and turns on the domains they belong to.
pub const EVENTS: &[&str] = &[
    "Runtime.exceptionThrown",
    "Runtime.consoleAPICalled",
    "Network.requestWillBeSent",
    "Network.responseReceived",
    "Network.loadingFailed",
];

/// The protocol domains to enable so that [`EVENTS`] arrive, with the
/// parameters to enable them with: the network domain keeps response bodies
/// for a client that asks for them, and nobody here does.
pub const DOMAINS: &[(&str, &str)] = &[
    ("Runtime", "{}"),
    (
        "Network",
        r#"{"maxTotalBufferSize":1048576,"maxResourceBufferSize":262144}"#,
    ),
];

#[derive(Clone, Debug, PartialEq)]
pub struct LoggedIssue {
    /// Counts up over the life of the log, to tell what came before a page
    /// load from what came after.
    seq: u64,
    pub issue: PageIssue,
    /// How long a request took to be answered, in milliseconds.
    pub duration_ms: Option<u64>,
    /// When it happened, as shown in the list.
    pub time: String,
}

#[derive(Debug)]
struct PendingRequest {
    method: String,
    path: Option<String>,
    /// The protocol's monotonic clock, in seconds.
    started: f64,
    /// The order requests were noted in, to drop the oldest when the table is full.
    order: u64,
}

#[derive(Debug, Default)]
pub struct PageLog {
    issues: VecDeque<LoggedIssue>,
    pending: HashMap<String, PendingRequest>,
    next_seq: u64,
    next_order: u64,
    /// Set when the tab starts going to another document: issues from before
    /// this are about the old page, and go when the new one starts loading.
    boundary: Option<u64>,
}

impl PageLog {
    pub fn len(&self) -> usize {
        self.issues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn issues(&self) -> impl Iterator<Item = &LoggedIssue> {
        self.issues.iter()
    }

    /// The issues as they are sent to an agent, oldest first.
    pub fn to_page_issues(&self) -> Vec<PageIssue> {
        self.issues
            .iter()
            .map(|logged| logged.issue.clone())
            .collect()
    }

    pub fn clear(&mut self) {
        self.issues.clear();
        self.pending.clear();
        self.boundary = None;
    }

    /// The tab is going from the page at `from` to the one at `to`. What was
    /// logged is about the old page, but the new page's own request may fail
    /// before it starts loading, and a navigation can still be cancelled: the
    /// old issues go in [`Self::content_loading`]. Moving to another place in
    /// the same document (`#section`) keeps the page, and so its issues.
    pub fn navigation_started(&mut self, from: &str, to: &str) {
        self.boundary = (!is_fragment_navigation(from, to)).then_some(self.next_seq + 1);
    }

    /// The new document started loading: drop what was reported about the
    /// page before it.
    pub fn content_loading(&mut self) {
        if let Some(boundary) = self.boundary.take() {
            self.issues.retain(|logged| logged.seq >= boundary);
        }
    }

    /// Records what a DevTools event says, if it is about something wrong.
    /// Returns whether the list changed.
    pub fn apply_event(&mut self, method: &str, params_json: &str, time: &str) -> bool {
        if !EVENTS.contains(&method) {
            return false;
        }
        let Ok(params) = serde_json::from_str::<Value>(params_json) else {
            return false;
        };
        match method {
            "Runtime.exceptionThrown" => match exception_issue(&params["exceptionDetails"]) {
                Some(issue) => self.push(issue, None, time),
                None => false,
            },
            "Runtime.consoleAPICalled" => match console_issue(&params) {
                Some(issue) => self.push(issue, None, time),
                None => false,
            },
            "Network.requestWillBeSent" => {
                self.note_request(&params);
                false
            }
            "Network.responseReceived" => self.finish_request(&params, time),
            "Network.loadingFailed" => self.fail_request(&params, time),
            _ => false,
        }
    }

    fn push(&mut self, issue: PageIssue, duration_ms: Option<u64>, time: &str) -> bool {
        if self.issues.len() == MAX_ISSUES {
            self.issues.pop_front();
        }
        self.next_seq += 1;
        self.issues.push_back(LoggedIssue {
            seq: self.next_seq,
            issue: sanitize(issue),
            duration_ms,
            time: time.to_string(),
        });
        true
    }

    fn note_request(&mut self, params: &Value) {
        let Some(id) = params["requestId"].as_str() else {
            return;
        };
        if self.pending.len() >= MAX_PENDING_REQUESTS
            && !self.pending.contains_key(id)
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, request)| request.order)
                .map(|(id, _)| id.clone())
        {
            self.pending.remove(&oldest);
        }
        self.next_order += 1;
        self.pending.insert(
            id.to_string(),
            PendingRequest {
                method: params["request"]["method"]
                    .as_str()
                    .unwrap_or("GET")
                    .to_string(),
                path: request_path(params["request"]["url"].as_str().unwrap_or_default()),
                started: params["timestamp"].as_f64().unwrap_or_default(),
                order: self.next_order,
            },
        );
    }

    fn finish_request(&mut self, params: &Value, time: &str) -> bool {
        let pending = params["requestId"]
            .as_str()
            .and_then(|id| self.pending.remove(id));
        let status = params["response"]["status"].as_u64().unwrap_or(0);
        if status < 400 {
            return false;
        }
        let Some(path) = request_path(params["response"]["url"].as_str().unwrap_or_default())
        else {
            return false;
        };
        // The browser asks for the site's icon on its own; a site without
        // one is not a problem the person caused or can see.
        if status == 404 && path == "/favicon.ico" {
            return false;
        }
        let (method, duration_ms) = request_timing(pending, params);
        self.push(
            PageIssue::Request {
                method,
                path,
                status: status.to_string(),
            },
            duration_ms,
            time,
        )
    }

    fn fail_request(&mut self, params: &Value, time: &str) -> bool {
        let pending = params["requestId"]
            .as_str()
            .and_then(|id| self.pending.remove(id));
        // A request the page itself gave up on (a navigation away, an
        // aborted fetch) did not fail.
        if params["canceled"].as_bool().unwrap_or(false) {
            return false;
        }
        let Some(pending) = pending else {
            return false;
        };
        let reason = params["errorText"].as_str().unwrap_or("failed");
        let reason = reason.strip_prefix("net::").unwrap_or(reason);
        if reason == "ERR_ABORTED" {
            return false;
        }
        let Some(path) = pending.path else {
            return false;
        };
        let started = pending.started;
        let duration_ms = params["timestamp"]
            .as_f64()
            .map(|ended| ((ended - started) * 1000.).max(0.).round() as u64);
        self.push(
            PageIssue::Request {
                method: pending.method,
                path,
                status: reason.to_string(),
            },
            duration_ms,
            time,
        )
    }
}

/// Text from a page, safe to show and to paste: control characters (escape
/// sequences, C1 controls, newlines) are gone, and it is not longer than `max`
/// characters.
pub fn clean_text(text: &str, max: usize) -> String {
    let mut cleaned = String::new();
    for (count, character) in text
        .chars()
        .map(|character| {
            if matches!(character, '\n' | '\r' | '\t') {
                ' '
            } else {
                character
            }
        })
        .filter(|character| !character.is_control())
        .enumerate()
    {
        if count == max {
            cleaned.push('…');
            break;
        }
        cleaned.push(character);
    }
    cleaned
}

fn sanitize(issue: PageIssue) -> PageIssue {
    match issue {
        PageIssue::Console { message, location } => PageIssue::Console {
            message: clean_text(&message, MAX_TEXT_CHARS),
            location: location.map(|location| clean_text(&location, MAX_TEXT_CHARS)),
        },
        PageIssue::Request {
            method,
            path,
            status,
        } => PageIssue::Request {
            method: clean_text(&method, 16),
            path: clean_text(&path, MAX_PATH_CHARS),
            status: clean_text(&status, 64),
        },
    }
}

fn request_timing(pending: Option<PendingRequest>, params: &Value) -> (String, Option<u64>) {
    match pending {
        Some(pending) => {
            let duration = params["timestamp"]
                .as_f64()
                .map(|ended| ((ended - pending.started) * 1000.).max(0.).round() as u64);
            (pending.method, duration)
        }
        None => ("GET".to_string(), None),
    }
}

/// The path of an http(s) address; `None` for anything else (`data:`,
/// `blob:`, `chrome-extension:`), which is not a request to a server.
pub fn request_path(address: &str) -> Option<String> {
    let url = url::Url::parse(address).ok()?;
    matches!(url.scheme(), "http" | "https" | "ws" | "wss").then(|| url.path().to_string())
}

/// `src/App.tsx:42` for a script address and a 1-based line: the path on the
/// page's own server, or the whole address for scripts from elsewhere.
pub fn script_location(address: &str, line: u64) -> Option<String> {
    if address.is_empty() {
        return None;
    }
    let shown = match url::Url::parse(address) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => {
            let path = url.path().trim_start_matches('/');
            if path.is_empty() {
                // An inline script of the page itself: the page is the file.
                "/".to_string()
            } else {
                path.to_string()
            }
        }
        _ => address.to_string(),
    };
    Some(format!("{shown}:{line}"))
}

/// Whether going from `from` to `to` only changes the `#fragment`, which
/// scrolls the same document instead of loading another one.
pub fn is_fragment_navigation(from: &str, to: &str) -> bool {
    let (Ok(mut from), Ok(mut to)) = (url::Url::parse(from), url::Url::parse(to)) else {
        return false;
    };
    if to.fragment().is_none() || from.fragment() == to.fragment() {
        return false;
    }
    from.set_fragment(None);
    to.set_fragment(None);
    from == to
}

fn exception_issue(details: &Value) -> Option<PageIssue> {
    if details.is_null() {
        return None;
    }
    let exception = &details["exception"];
    let message = exception["description"]
        .as_str()
        .and_then(first_line)
        .or_else(|| {
            exception["value"]
                .as_str()
                .map(|value| format!("Uncaught {value}"))
        })
        .or_else(|| {
            let text = details["text"].as_str()?;
            (!text.is_empty()).then(|| text.to_string())
        })?;
    let frame = &details["stackTrace"]["callFrames"][0];
    let (address, line) = match details["url"].as_str().filter(|url| !url.is_empty()) {
        Some(address) => (address, details["lineNumber"].as_u64()),
        None => (
            frame["url"].as_str().unwrap_or_default(),
            frame["lineNumber"].as_u64(),
        ),
    };
    Some(PageIssue::Console {
        message,
        location: script_location(address, line.map_or(0, |line| line + 1)),
    })
}

fn console_issue(params: &Value) -> Option<PageIssue> {
    if !matches!(params["type"].as_str(), Some("error" | "assert")) {
        return None;
    }
    let message = params["args"]
        .as_array()
        .map(|args| {
            args.iter()
                .filter_map(console_argument)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let message = first_line(&message).unwrap_or_default();
    if message.is_empty() {
        return None;
    }
    let frame = &params["stackTrace"]["callFrames"][0];
    let location = script_location(
        frame["url"].as_str().unwrap_or_default(),
        frame["lineNumber"].as_u64().map_or(0, |line| line + 1),
    );
    Some(PageIssue::Console { message, location })
}

fn console_argument(argument: &Value) -> Option<String> {
    match &argument["value"] {
        Value::String(text) => Some(text.chars().take(MAX_TEXT_CHARS * 2).collect()),
        Value::Null => argument["description"]
            .as_str()
            .or_else(|| argument["unserializableValue"].as_str())
            .map(str::to_string)
            .or_else(|| argument["type"].as_str().map(str::to_string)),
        other => Some(other.to_string()),
    }
}

/// The first non-empty line, or `None` if there is none. A stack trace in an
/// error's description is left out: the location says where it happened.
fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// The time shown next to an issue.
pub fn time_label() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exception(description: &str, url: &str, line: u64) -> String {
        json!({
            "timestamp": 1.0,
            "exceptionDetails": {
                "exceptionId": 1,
                "text": "Uncaught",
                "lineNumber": line,
                "columnNumber": 4,
                "url": url,
                "exception": {
                    "type": "object",
                    "subtype": "error",
                    "className": "TypeError",
                    "description": description,
                },
            },
        })
        .to_string()
    }

    fn request(id: &str, method: &str, url: &str, at: f64) -> String {
        json!({
            "requestId": id,
            "timestamp": at,
            "request": { "url": url, "method": method },
        })
        .to_string()
    }

    fn response(id: &str, url: &str, status: u64, at: f64) -> String {
        json!({
            "requestId": id,
            "timestamp": at,
            "response": { "url": url, "status": status },
        })
        .to_string()
    }

    #[test]
    fn an_uncaught_exception_has_its_message_and_place() {
        let mut log = PageLog::default();
        let changed = log.apply_event(
            "Runtime.exceptionThrown",
            &exception(
                "TypeError: Cannot read properties of undefined (reading 'map')\n    at App (http://127.0.0.1:5173/src/App.tsx:42:11)",
                "http://127.0.0.1:5173/src/App.tsx?t=17",
                41,
            ),
            "18:20:41",
        );
        assert!(changed);
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Console {
                message: "TypeError: Cannot read properties of undefined (reading 'map')".into(),
                location: Some("src/App.tsx:42".into()),
            }]
        );
        assert_eq!(log.issues().next().unwrap().time, "18:20:41");
    }

    #[test]
    fn a_thrown_string_is_an_uncaught_value() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.exceptionThrown",
            &json!({"exceptionDetails": {
                "text": "Uncaught", "lineNumber": 0, "url": "http://localhost/a.js",
                "exception": {"type": "string", "value": "boom"},
            }})
            .to_string(),
            "t",
        );
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Console {
                message: "Uncaught boom".into(),
                location: Some("a.js:1".into()),
            }]
        );
    }

    #[test]
    fn only_console_errors_are_kept() {
        let mut log = PageLog::default();
        let call = |kind: &str, text: &str| {
            json!({
                "type": kind,
                "args": [{"type": "string", "value": text}],
                "stackTrace": {"callFrames": [
                    {"url": "http://localhost:3000/static/js/main.js", "lineNumber": 9}
                ]},
            })
            .to_string()
        };
        assert!(!log.apply_event("Runtime.consoleAPICalled", &call("log", "hello"), "t"));
        assert!(!log.apply_event("Runtime.consoleAPICalled", &call("warning", "careful"), "t"));
        assert!(log.apply_event("Runtime.consoleAPICalled", &call("error", "no token"), "t"));
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Console {
                message: "no token".into(),
                location: Some("static/js/main.js:10".into()),
            }]
        );
    }

    #[test]
    fn console_arguments_are_joined() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.consoleAPICalled",
            &json!({"type": "error", "args": [
                {"type": "string", "value": "failed to load"},
                {"type": "number", "value": 404},
                {"type": "object", "subtype": "error", "description": "Error: nope\n    at x"},
            ]})
            .to_string(),
            "t",
        );
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Console {
                message: "failed to load 404 Error: nope".into(),
                location: None,
            }]
        );
    }

    #[test]
    fn a_failing_status_is_kept_with_the_request() {
        let mut log = PageLog::default();
        let url = "http://127.0.0.1:5173/api/todos?page=2";
        log.apply_event(
            "Network.requestWillBeSent",
            &request("7", "GET", url, 100.0),
            "t",
        );
        assert!(log.apply_event(
            "Network.responseReceived",
            &response("7", url, 500, 100.12),
            "18:20:41",
        ));
        let logged = log.issues().next().unwrap();
        assert_eq!(
            logged.issue,
            PageIssue::Request {
                method: "GET".into(),
                path: "/api/todos".into(),
                status: "500".into(),
            }
        );
        assert_eq!(logged.duration_ms, Some(120));
    }

    #[test]
    fn answered_requests_are_not_issues() {
        let mut log = PageLog::default();
        for (id, status) in [("1", 200), ("2", 204), ("3", 301), ("4", 304)] {
            let url = "http://localhost/ok";
            log.apply_event(
                "Network.requestWillBeSent",
                &request(id, "GET", url, 1.0),
                "t",
            );
            assert!(!log.apply_event(
                "Network.responseReceived",
                &response(id, url, status, 1.1),
                "t"
            ));
        }
        assert!(log.is_empty());
    }

    #[test]
    fn a_missing_icon_is_not_an_issue_but_other_missing_files_are() {
        let mut log = PageLog::default();
        for (id, url) in [
            ("1", "http://localhost/favicon.ico"),
            ("2", "http://localhost/missing.png"),
        ] {
            log.apply_event(
                "Network.requestWillBeSent",
                &request(id, "GET", url, 1.0),
                "t",
            );
            log.apply_event(
                "Network.responseReceived",
                &response(id, url, 404, 1.1),
                "t",
            );
        }
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Request {
                method: "GET".into(),
                path: "/missing.png".into(),
                status: "404".into(),
            }]
        );
    }

    #[test]
    fn a_request_that_failed_has_the_reason() {
        let mut log = PageLog::default();
        let url = "http://localhost:9/api";
        log.apply_event(
            "Network.requestWillBeSent",
            &request("9", "POST", url, 5.0),
            "t",
        );
        assert!(
            log.apply_event(
                "Network.loadingFailed",
                &json!({
                    "requestId": "9",
                    "timestamp": 5.25,
                    "errorText": "net::ERR_CONNECTION_REFUSED",
                    "canceled": false,
                })
                .to_string(),
                "t",
            )
        );
        let logged = log.issues().next().unwrap();
        assert_eq!(
            logged.issue,
            PageIssue::Request {
                method: "POST".into(),
                path: "/api".into(),
                status: "ERR_CONNECTION_REFUSED".into(),
            }
        );
        assert_eq!(logged.duration_ms, Some(250));
    }

    #[test]
    fn a_request_the_page_gave_up_on_is_not_an_issue() {
        let mut log = PageLog::default();
        log.apply_event(
            "Network.requestWillBeSent",
            &request("1", "GET", "http://localhost/slow", 1.0),
            "t",
        );
        assert!(!log.apply_event(
            "Network.loadingFailed",
            &json!({"requestId": "1", "timestamp": 2.0, "errorText": "net::ERR_ABORTED", "canceled": true})
                .to_string(),
            "t",
        ));
        assert!(log.is_empty());
        assert!(log.pending.is_empty());
    }

    #[test]
    fn only_the_last_fifty_are_kept() {
        let mut log = PageLog::default();
        for index in 0..(MAX_ISSUES + 7) {
            log.apply_event(
                "Runtime.consoleAPICalled",
                &json!({"type": "error", "args": [{"type": "string", "value": format!("error {index}")}]})
                    .to_string(),
                "t",
            );
        }
        assert_eq!(log.len(), MAX_ISSUES);
        let first = log.issues().next().unwrap();
        assert_eq!(
            first.issue,
            PageIssue::Console {
                message: "error 7".into(),
                location: None,
            }
        );
        let last = log.issues().last().unwrap();
        assert_eq!(
            last.issue,
            PageIssue::Console {
                message: format!("error {}", MAX_ISSUES + 6),
                location: None,
            }
        );
    }

    #[test]
    fn going_to_another_page_empties_the_log() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.exceptionThrown",
            &exception("Error: x", "http://localhost/a.js", 0),
            "t",
        );
        log.apply_event(
            "Network.requestWillBeSent",
            &request("1", "GET", "http://localhost/x", 1.0),
            "t",
        );
        assert_eq!(log.len(), 1);

        // Scrolling to a heading is the same page.
        log.navigation_started("http://localhost/docs", "http://localhost/docs#intro");
        log.content_loading();
        assert_eq!(log.len(), 1);

        // Going to another page keeps the issues until it starts loading ...
        log.navigation_started("http://localhost/docs", "http://localhost/other");
        assert_eq!(log.len(), 1);
        log.content_loading();
        assert!(log.is_empty());

        // ... and reloading the same address is another page load too.
        log.apply_event(
            "Runtime.exceptionThrown",
            &exception("Error: y", "http://localhost/docs", 0),
            "t",
        );
        log.navigation_started("http://localhost/docs#intro", "http://localhost/docs#intro");
        log.content_loading();
        assert!(log.is_empty());
    }

    #[test]
    fn a_cancelled_navigation_keeps_the_issues() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.exceptionThrown",
            &exception("Error: x", "http://localhost/a.js", 0),
            "t",
        );
        log.navigation_started("http://localhost/a", "http://localhost/b");
        // The navigation never loaded anything. A later load of the same
        // page's content (a script's document.write, say) starts nothing new.
        assert_eq!(log.len(), 1);
        log.navigation_started("http://localhost/a", "http://localhost/a#x");
        log.content_loading();
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn what_the_new_page_reports_before_it_loads_is_kept() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.exceptionThrown",
            &exception("Error: old", "http://localhost/a.js", 0),
            "t",
        );
        log.navigation_started("http://localhost/a", "http://localhost/b");
        // The new page's own document answers 500 before it commits.
        let url = "http://localhost/b";
        log.apply_event(
            "Network.requestWillBeSent",
            &request("5", "GET", url, 1.0),
            "t",
        );
        log.apply_event(
            "Network.responseReceived",
            &response("5", url, 500, 1.1),
            "t",
        );
        log.content_loading();
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Request {
                method: "GET".into(),
                path: "/b".into(),
                status: "500".into(),
            }]
        );
    }

    #[test]
    fn control_characters_never_get_through() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.consoleAPICalled",
            &json!({"type": "error", "args": [
                {"type": "string", "value": "bad \u{1b}[31mred\u{9b}2J\u{7f} end\ttab"},
            ], "stackTrace": {"callFrames": [
                {"url": "http://localhost/\u{1b}x.js", "lineNumber": 0}
            ]}})
            .to_string(),
            "t",
        );
        log.apply_event(
            "Network.requestWillBeSent",
            &request("1", "GE\u{1b}T", "http://localhost/a%00b/\u{9d}", 1.0),
            "t",
        );
        log.apply_event(
            "Network.loadingFailed",
            &json!({"requestId": "1", "timestamp": 2.0, "errorText": "net::ERR_\u{1b}X", "canceled": false})
                .to_string(),
            "t",
        );
        for issue in log.to_page_issues() {
            let texts: Vec<String> = match issue {
                PageIssue::Console { message, location } => {
                    assert_eq!(message, "bad [31mred2J end tab");
                    vec![message, location.unwrap()]
                }
                PageIssue::Request {
                    method,
                    path,
                    status,
                } => vec![method, path, status],
            };
            for text in texts {
                assert!(!text.chars().any(char::is_control), "{text:?}");
            }
        }
        assert_eq!(log.len(), 2);
    }

    #[test]
    fn long_messages_and_paths_are_cut() {
        let mut log = PageLog::default();
        log.apply_event(
            "Runtime.exceptionThrown",
            &exception(&"x".repeat(100_000), "http://localhost/a.js", 0),
            "t",
        );
        let long_path = format!("http://localhost/{}", "p".repeat(5000));
        log.apply_event(
            "Network.requestWillBeSent",
            &request("1", "GET", &long_path, 1.0),
            "t",
        );
        log.apply_event(
            "Network.responseReceived",
            &response("1", &long_path, 500, 1.1),
            "t",
        );
        let issues = log.to_page_issues();
        let PageIssue::Console { message, .. } = &issues[0] else {
            panic!("{issues:?}");
        };
        assert_eq!(message.chars().count(), MAX_TEXT_CHARS + 1);
        assert!(message.ends_with('…'));
        let PageIssue::Request { path, .. } = &issues[1] else {
            panic!("{issues:?}");
        };
        assert_eq!(path.chars().count(), MAX_PATH_CHARS + 1);
    }

    #[test]
    fn a_full_request_table_drops_the_oldest_not_the_newest() {
        let mut log = PageLog::default();
        for index in 0..(MAX_PENDING_REQUESTS + 10) {
            log.apply_event(
                "Network.requestWillBeSent",
                &request(&index.to_string(), "POST", "http://localhost/x", 1.0),
                "t",
            );
        }
        assert_eq!(log.pending.len(), MAX_PENDING_REQUESTS);
        assert!(!log.pending.contains_key("0"));
        assert!(
            log.pending
                .contains_key(&(MAX_PENDING_REQUESTS + 9).to_string())
        );
        // The newest request is still named by its own method.
        let newest = (MAX_PENDING_REQUESTS + 9).to_string();
        log.apply_event(
            "Network.responseReceived",
            &response(&newest, "http://localhost/x", 503, 1.5),
            "t",
        );
        assert_eq!(
            log.to_page_issues(),
            vec![PageIssue::Request {
                method: "POST".into(),
                path: "/x".into(),
                status: "503".into(),
            }]
        );
    }

    #[test]
    fn fragment_navigation_is_only_a_changed_fragment() {
        assert!(is_fragment_navigation("http://a/b", "http://a/b#c"));
        assert!(is_fragment_navigation("http://a/b#c", "http://a/b#d"));
        assert!(!is_fragment_navigation("http://a/b#c", "http://a/b#c"));
        assert!(!is_fragment_navigation("http://a/b#c", "http://a/b"));
        assert!(!is_fragment_navigation("http://a/b", "http://a/other#c"));
        assert!(!is_fragment_navigation("", "http://a/b#c"));
    }

    #[test]
    fn locations_are_short() {
        assert_eq!(
            script_location("http://127.0.0.1:5173/src/App.tsx?t=1#x", 42).as_deref(),
            Some("src/App.tsx:42")
        );
        assert_eq!(
            script_location("http://localhost:3000/", 3).as_deref(),
            Some("/:3")
        );
        assert_eq!(script_location("", 3), None);
        assert_eq!(
            script_location("webpack-internal:///./a.js", 9).as_deref(),
            Some("webpack-internal:///./a.js:9")
        );
    }

    #[test]
    fn requests_that_are_not_to_a_server_are_skipped() {
        assert_eq!(request_path("data:text/plain,hi"), None);
        assert_eq!(request_path("blob:http://a/1"), None);
        assert_eq!(request_path("https://a.b/c/d?e=1").as_deref(), Some("/c/d"));
    }

    #[test]
    fn unrelated_and_broken_events_change_nothing() {
        let mut log = PageLog::default();
        assert!(!log.apply_event("Page.loadEventFired", "{}", "t"));
        assert!(!log.apply_event("Runtime.exceptionThrown", "not json", "t"));
        assert!(!log.apply_event("Runtime.exceptionThrown", "{}", "t"));
        assert!(!log.apply_event("Network.responseReceived", "{}", "t"));
        assert!(log.is_empty());
    }
}
