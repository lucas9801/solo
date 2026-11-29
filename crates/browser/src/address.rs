//! Turning what people type or click into a URL, and deciding where a link opens.

use url::{Host, Url};

/// Where links from the terminal, the Markdown preview and the timeline open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenLinksIn {
    /// Local addresses in Solo's browser, everything else in the system browser.
    #[default]
    LocalInSolo,
    AllInSolo,
    AllInSystem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Solo,
    System,
}

/// Where `url` opens under `setting`. `alternate` (Ctrl+Shift+click) picks the
/// other one. Only http(s) and local file URLs can open in Solo.
pub fn link_target(url: &str, setting: OpenLinksIn, alternate: bool) -> LinkTarget {
    let parsed = Url::parse(url).ok();
    let can_open_in_solo = parsed.as_ref().is_some_and(is_allowed_in_solo);
    if !can_open_in_solo {
        return LinkTarget::System;
    }
    let preferred = match setting {
        OpenLinksIn::AllInSolo => LinkTarget::Solo,
        OpenLinksIn::AllInSystem => LinkTarget::System,
        OpenLinksIn::LocalInSolo => {
            if parsed.as_ref().is_some_and(is_local) {
                LinkTarget::Solo
            } else {
                LinkTarget::System
            }
        }
    };
    match (preferred, alternate) {
        (target, false) => target,
        (LinkTarget::Solo, true) => LinkTarget::System,
        (LinkTarget::System, true) => LinkTarget::Solo,
    }
}

/// http, https, and HTML and PDF files on this computer.
pub fn is_allowed_in_solo(url: &Url) -> bool {
    match url.scheme() {
        "http" | "https" => url.host().is_some(),
        "file" => url
            .to_file_path()
            .ok()
            .and_then(|path| {
                path.extension()
                    .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            })
            .is_some_and(|extension| matches!(extension.as_str(), "html" | "htm" | "pdf")),
        "about" => url.as_str() == "about:blank",
        _ => false,
    }
}

/// localhost, 127.0.0.1 (all of 127/8), [::1], *.localhost, and local files.
/// A file on another computer (`file://server/share/a.html`, `\\server\share`)
/// is not local: opening it connects to that computer, sending it the
/// person's Windows credentials.
pub fn is_local(url: &Url) -> bool {
    if url.scheme() == "file" {
        return match url.host() {
            None => true,
            Some(Host::Domain(domain)) => {
                domain.is_empty() || domain.eq_ignore_ascii_case("localhost")
            }
            Some(_) => false,
        };
    }
    match url.host() {
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost" || domain.ends_with(".localhost")
        }
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// What the address bar does with what was typed: `5173` and `localhost:5173`
/// become `http://localhost:5173/`; a bare host gets `https://` unless it is
/// local; paths to HTML files become file URLs. Returns `None` for text that
/// is not an address Solo's browser opens.
pub fn normalize_address(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if let Ok(port) = input.parse::<u16>() {
        if port == 0 {
            return None;
        }
        return Some(format!("http://localhost:{port}/"));
    }
    if looks_like_windows_path(input) || input.starts_with('/') && !input.starts_with("//") {
        let url = Url::from_file_path(input).ok()?;
        return is_allowed_in_solo(&url).then(|| url.to_string());
    }
    if let Some((scheme, _)) = input.split_once("://") {
        let url = Url::parse(input).ok()?;
        if !scheme.eq_ignore_ascii_case(url.scheme()) {
            return None;
        }
        return is_allowed_in_solo(&url).then(|| url.to_string());
    }
    if input.eq_ignore_ascii_case("about:blank") {
        return Some("about:blank".to_string());
    }
    if input.contains(char::is_whitespace) {
        return None;
    }
    // A host, optionally with port and path: `localhost:5173/settings`, `example.com`.
    let host_part = input
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let host_name = host_name_of(&host_part);
    let local = host_name == "localhost"
        || host_name.ends_with(".localhost")
        || host_name == "[::1]"
        || host_name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback());
    let scheme = if local || is_private_address(&host_name) {
        "http"
    } else if host_name.contains('.') || host_name.starts_with('[') {
        "https"
    } else {
        return None;
    };
    let url = Url::parse(&format!("{scheme}://{input}")).ok()?;
    is_allowed_in_solo(&url).then(|| url.to_string())
}

fn host_name_of(host_and_port: &str) -> String {
    if host_and_port.starts_with('[') {
        return host_and_port
            .split_inclusive(']')
            .next()
            .unwrap_or(host_and_port)
            .to_string();
    }
    host_and_port
        .split(':')
        .next()
        .unwrap_or(host_and_port)
        .to_string()
}

fn is_private_address(host: &str) -> bool {
    host.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|address| address.is_private() || address.is_link_local())
}

fn looks_like_windows_path(input: &str) -> bool {
    let bytes = input.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || input.starts_with("\\\\")
}

/// What the address bar shows for `url`: no scheme for http(s), no trailing
/// slash on a bare host.
pub fn display_address(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return url.to_string();
    };
    match parsed.scheme() {
        "http" | "https" => {
            let without_scheme = &url[parsed.scheme().len() + 3..];
            if parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none() {
                without_scheme.trim_end_matches('/').to_string()
            } else {
                without_scheme.to_string()
            }
        }
        _ => url.to_string(),
    }
}

/// Two URLs are the same page when they only differ in a trailing slash or fragment.
pub fn same_page(a: &str, b: &str) -> bool {
    fn key(url: &str) -> String {
        match Url::parse(url) {
            Ok(mut parsed) => {
                parsed.set_fragment(None);
                parsed.to_string().trim_end_matches('/').to_string()
            }
            Err(_) => url.trim_end_matches('/').to_string(),
        }
    }
    key(a) == key(b)
}

/// A page visited before, as the history keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub visits: u32,
    pub last_visited: i64,
}

/// A tab that is open now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTab {
    pub url: String,
    pub title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionSource {
    /// The tab at this position of the list given to [`suggest`].
    OpenTab(usize),
    History,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub source: SuggestionSource,
}

pub const MAX_SUGGESTIONS: usize = 8;

/// What the address bar lists for `typed`: open tabs first, then pages
/// visited (the most visited first, then the most recent), at most
/// [`MAX_SUGGESTIONS`]. Every word typed has to be in the address or title.
pub fn suggest(typed: &str, open_tabs: &[OpenTab], history: &[HistoryEntry]) -> Vec<Suggestion> {
    let words: Vec<String> = typed
        .split_whitespace()
        .map(|word| word.to_lowercase())
        .collect();
    if words.is_empty() {
        return Vec::new();
    }
    let matches = |url: &str, title: &str| {
        let haystack = format!("{} {}", display_address(url), title).to_lowercase();
        words.iter().all(|word| haystack.contains(word.as_str()))
    };

    let mut suggestions: Vec<Suggestion> = Vec::new();
    let already_listed = |suggestions: &[Suggestion], url: &str| {
        suggestions
            .iter()
            .any(|suggestion| same_page(&suggestion.url, url))
    };
    for (index, tab) in open_tabs.iter().enumerate() {
        if !tab.url.is_empty()
            && matches(&tab.url, &tab.title)
            && !already_listed(&suggestions, &tab.url)
        {
            suggestions.push(Suggestion {
                url: tab.url.clone(),
                title: tab.title.clone(),
                source: SuggestionSource::OpenTab(index),
            });
        }
    }
    let mut visited: Vec<&HistoryEntry> = history
        .iter()
        .filter(|entry| matches(&entry.url, &entry.title))
        .collect();
    visited.sort_by(|a, b| {
        b.visits
            .cmp(&a.visits)
            .then(b.last_visited.cmp(&a.last_visited))
    });
    for entry in visited {
        if !already_listed(&suggestions, &entry.url) {
            suggestions.push(Suggestion {
                url: entry.url.clone(),
                title: entry.title.clone(),
                source: SuggestionSource::History,
            });
        }
    }
    suggestions.truncate(MAX_SUGGESTIONS);
    suggestions
}

/// The most characters of an address or title the history keeps.
pub const MAX_HISTORY_TEXT: usize = 2048;

/// Whether the history keeps `url`: web pages, and HTML files on this
/// computer (not on another computer's share, and not PDFs).
pub fn is_recordable(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "http" | "https" => parsed.host().is_some(),
        "file" => {
            parsed.host().is_none()
                && std::path::Path::new(parsed.path())
                    .extension()
                    .is_some_and(|extension| {
                        extension.eq_ignore_ascii_case("html")
                            || extension.eq_ignore_ascii_case("htm")
                    })
        }
        _ => false,
    }
}

/// Whether two URLs have the same scheme, host and port, whatever their
/// paths. `localhost`, `127.0.0.1` and `[::1]` are one host.
pub fn same_origin(a: &str, b: &str) -> bool {
    fn key(url: &str) -> Option<(String, String, u16)> {
        let parsed = Url::parse(url).ok()?;
        let host = match parsed.host()? {
            Host::Domain(domain) => {
                let domain = domain.trim_end_matches('.').to_ascii_lowercase();
                if domain == "localhost" {
                    "loopback".to_string()
                } else {
                    domain
                }
            }
            Host::Ipv4(address) if address.is_loopback() => "loopback".to_string(),
            Host::Ipv6(address) if address.is_loopback() => "loopback".to_string(),
            Host::Ipv4(address) => address.to_string(),
            Host::Ipv6(address) => address.to_string(),
        };
        Some((
            parsed.scheme().to_string(),
            host,
            parsed.port_or_known_default()?,
        ))
    }
    match (key(a), key(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// What the history keeps of `url`: no user name, password or fragment, which
/// may be secrets and do not name another page. `None` for pages it leaves
/// out, and for addresses too long to be one.
pub fn history_url(url: &str) -> Option<String> {
    if !is_recordable(url) {
        return None;
    }
    let mut parsed = Url::parse(url).ok()?;
    parsed.set_username("").ok();
    parsed.set_password(None).ok();
    parsed.set_fragment(None);
    let kept = parsed.to_string();
    (kept.len() <= MAX_HISTORY_TEXT).then_some(kept)
}

/// The title the history keeps for the page at `url`: none when the page has
/// no title (the web view then reports its address).
pub fn history_title(title: &str, url: &str) -> Option<String> {
    let title = title.trim();
    let bare = |text: &str| text.trim_end_matches('/').to_string();
    if title.is_empty() || bare(title) == bare(url) || bare(title) == bare(&display_address(url)) {
        return None;
    }
    Some(title.chars().take(MAX_HISTORY_TEXT).collect())
}

/// The site `url` belongs to, which zoom is remembered for: the host of a web
/// address. Local files have none.
pub fn site_of(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    match parsed.scheme() {
        "http" | "https" => parsed.host_str().map(|host| host.to_ascii_lowercase()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_origin_ignores_path_and_loopback_spelling() {
        assert!(same_origin("http://localhost:5173/", "http://localhost:5173/app/x?y#z"));
        assert!(same_origin("http://localhost:5173/", "http://127.0.0.1:5173/base/"));
        assert!(same_origin("http://[::1]:5173/", "http://localhost:5173"));
        assert!(!same_origin("http://localhost:5173/", "https://localhost:5173/"));
        assert!(!same_origin("http://localhost:5173/", "http://localhost:5174/"));
        assert!(!same_origin("http://localhost:5173/", "http://example.com:5173/"));
        assert!(!same_origin("about:blank", "about:blank"));
        assert!(same_origin("http://localhost/", "http://localhost:80/"));
    }

    #[test]
    fn port_and_host_become_local_urls() {
        assert_eq!(
            normalize_address("5173").as_deref(),
            Some("http://localhost:5173/")
        );
        assert_eq!(
            normalize_address("localhost:5173").as_deref(),
            Some("http://localhost:5173/")
        );
        assert_eq!(
            normalize_address(" localhost:5173/settings ").as_deref(),
            Some("http://localhost:5173/settings")
        );
        assert_eq!(
            normalize_address("127.0.0.1:8080").as_deref(),
            Some("http://127.0.0.1:8080/")
        );
        assert_eq!(
            normalize_address("[::1]:3000").as_deref(),
            Some("http://[::1]:3000/")
        );
        assert_eq!(
            normalize_address("app.localhost:3000").as_deref(),
            Some("http://app.localhost:3000/")
        );
        assert_eq!(
            normalize_address("192.168.1.20:8000").as_deref(),
            Some("http://192.168.1.20:8000/")
        );
    }

    #[test]
    fn other_hosts_get_https() {
        assert_eq!(
            normalize_address("example.com").as_deref(),
            Some("https://example.com/")
        );
        assert_eq!(
            normalize_address("example.com/docs?q=1").as_deref(),
            Some("https://example.com/docs?q=1")
        );
        assert_eq!(
            normalize_address("http://example.com").as_deref(),
            Some("http://example.com/")
        );
    }

    #[test]
    fn rejects_what_solo_does_not_open() {
        assert_eq!(normalize_address(""), None);
        assert_eq!(normalize_address("0"), None);
        assert_eq!(normalize_address("hello world"), None);
        assert_eq!(normalize_address("intranet"), None);
        assert_eq!(normalize_address("ftp://example.com"), None);
        assert_eq!(normalize_address("javascript:alert(1)"), None);
        assert_eq!(normalize_address("file:///C:/notes/readme.txt"), None);
    }

    #[cfg(windows)]
    #[test]
    fn html_files_become_file_urls() {
        assert_eq!(
            normalize_address(r"C:\site\index.html").as_deref(),
            Some("file:///C:/site/index.html")
        );
        assert_eq!(normalize_address(r"C:\site\notes.txt"), None);
        assert_eq!(
            normalize_address("file:///C:/site/page.HTM").as_deref(),
            Some("file:///C:/site/page.HTM")
        );
    }

    #[test]
    fn local_pdf_files_open_in_solo() {
        let allowed = |url: &str| is_allowed_in_solo(&Url::parse(url).unwrap());
        assert!(allowed("file:///C:/reports/capture.pdf"));
        assert!(allowed("file:///C:/reports/CAPTURE.PDF"));
        assert!(allowed("file:///C:/site/index.html"));
        assert!(!allowed("file:///C:/reports/capture.pdf.exe"));
        assert!(!allowed("file:///C:/reports/capture.docx"));
        assert!(!allowed("file:///C:/reports/pdf"));
        // A web address ending in .pdf is allowed because it is a web address.
        assert!(allowed("https://example.com/a.pdf"));
        assert_eq!(
            link_target(
                "file:///C:/reports/capture.pdf",
                OpenLinksIn::LocalInSolo,
                false
            ),
            LinkTarget::Solo
        );
        assert_eq!(
            link_target(
                "file:///C:/reports/capture.pdf",
                OpenLinksIn::AllInSystem,
                false
            ),
            LinkTarget::System
        );
        assert_eq!(
            link_target(
                "file:///C:/reports/capture.docx",
                OpenLinksIn::AllInSolo,
                false
            ),
            LinkTarget::System
        );
    }

    #[cfg(windows)]
    #[test]
    fn pdf_paths_become_file_urls() {
        assert_eq!(
            normalize_address(r"C:\reports\capture.pdf").as_deref(),
            Some("file:///C:/reports/capture.pdf")
        );
    }

    #[test]
    fn local_addresses() {
        let local = |url: &str| is_local(&Url::parse(url).unwrap());
        assert!(local("http://localhost:5173/"));
        assert!(local("http://LOCALHOST/"));
        assert!(local("http://127.0.0.1:8000/"));
        assert!(local("http://127.1.2.3/"));
        assert!(local("http://[::1]:3000/"));
        assert!(local("http://app.localhost/"));
        assert!(local("file:///C:/site/index.html"));
        assert!(local("file://localhost/C:/site/index.html"));
        // Another computer's share: not this one.
        assert!(!local("file://server/share/index.html"));
        assert!(!local("file://192.168.1.9/share/index.html"));
        assert!(!local("http://localhost.example.com/"));
        assert!(!local("http://192.168.1.2/"));
        assert!(!local("https://example.com/"));
    }

    #[test]
    fn link_targets_per_setting() {
        use LinkTarget::*;
        use OpenLinksIn::*;
        let local = "http://localhost:5173/";
        let remote = "https://example.com/";

        assert_eq!(link_target(local, LocalInSolo, false), Solo);
        assert_eq!(link_target(remote, LocalInSolo, false), System);
        assert_eq!(link_target(local, AllInSolo, false), Solo);
        assert_eq!(link_target(remote, AllInSolo, false), Solo);
        assert_eq!(link_target(local, AllInSystem, false), System);
        assert_eq!(link_target(remote, AllInSystem, false), System);

        // Ctrl+Shift+click opens the other way.
        assert_eq!(link_target(local, LocalInSolo, true), System);
        assert_eq!(link_target(remote, LocalInSolo, true), Solo);
        assert_eq!(link_target(remote, AllInSolo, true), System);
        assert_eq!(link_target(local, AllInSystem, true), Solo);

        // Never in Solo: other schemes.
        assert_eq!(link_target("mailto:a@b.c", AllInSolo, false), System);
        assert_eq!(link_target("vscode://file/x", AllInSolo, true), System);
    }

    #[test]
    fn display_and_same_page() {
        assert_eq!(display_address("http://localhost:5173/"), "localhost:5173");
        assert_eq!(
            display_address("http://localhost:5173/settings"),
            "localhost:5173/settings"
        );
        assert_eq!(display_address("about:blank"), "about:blank");
        assert!(same_page("http://localhost:5173", "http://localhost:5173/"));
        assert!(same_page(
            "http://localhost:5173/a#x",
            "http://localhost:5173/a"
        ));
        assert!(!same_page(
            "http://localhost:5173/a",
            "http://localhost:5173/b"
        ));
    }

    fn entry(url: &str, title: &str, visits: u32, last_visited: i64) -> HistoryEntry {
        HistoryEntry {
            url: url.into(),
            title: title.into(),
            visits,
            last_visited,
        }
    }

    #[test]
    fn suggestions_list_open_tabs_before_visited_pages() {
        let open = [
            OpenTab {
                url: "http://localhost:5173/".into(),
                title: "Todo".into(),
            },
            OpenTab {
                url: "https://example.com/".into(),
                title: "Example".into(),
            },
        ];
        let history = [
            entry("http://localhost:3000/docs", "API docs", 2, 100),
            entry("http://localhost:5173/", "Todo", 9, 300),
            entry("http://localhost:8080/", "", 2, 200),
            entry("https://example.com/", "Example", 5, 50),
        ];
        let urls: Vec<_> = suggest("loc", &open, &history)
            .into_iter()
            .map(|suggestion| (suggestion.url, suggestion.source))
            .collect();
        assert_eq!(
            urls,
            [
                (
                    "http://localhost:5173/".to_string(),
                    SuggestionSource::OpenTab(0)
                ),
                // Same visits: the more recent one first. The open tab is not listed twice.
                (
                    "http://localhost:8080/".to_string(),
                    SuggestionSource::History
                ),
                (
                    "http://localhost:3000/docs".to_string(),
                    SuggestionSource::History
                ),
            ]
        );
    }

    #[test]
    fn suggestions_rank_by_visits_then_recency_and_stop_at_eight() {
        let history: Vec<_> = (0..12)
            .map(|index| {
                entry(
                    &format!("http://localhost:{}/", 3000 + index),
                    "",
                    1,
                    index as i64,
                )
            })
            .chain([entry("http://localhost:9999/", "", 7, 0)])
            .collect();
        let suggestions = suggest("localhost", &[], &history);
        assert_eq!(suggestions.len(), MAX_SUGGESTIONS);
        assert_eq!(suggestions[0].url, "http://localhost:9999/");
        assert_eq!(suggestions[1].url, "http://localhost:3011/");
        assert_eq!(suggestions[7].url, "http://localhost:3005/");
    }

    #[test]
    fn suggestions_match_every_word_in_address_or_title() {
        let history = [entry(
            "https://github.com/lucas/solo",
            "Solo repository",
            1,
            1,
        )];
        assert_eq!(suggest("github solo", &[], &history).len(), 1);
        assert_eq!(suggest("repository HUB", &[], &history).len(), 1);
        assert!(suggest("github gitlab", &[], &history).is_empty());
        assert!(suggest("  ", &[], &history).is_empty());
        // The scheme is not part of what is shown, so it is not matched.
        assert!(suggest("https", &[], &history).is_empty());
    }

    #[test]
    fn history_keeps_web_pages_and_html_files_only() {
        assert!(is_recordable("http://localhost:5173/"));
        assert!(is_recordable("https://example.com/a?b=1"));
        assert!(is_recordable("file:///C:/site/index.html"));
        assert!(!is_recordable("file:///C:/reports/capture.pdf"));
        assert!(!is_recordable("file:///C:/notes/readme.txt"));
        assert!(!is_recordable("about:blank"));
        assert!(!is_recordable("javascript:alert(1)"));
        assert!(!is_recordable(""));
    }

    #[test]
    fn sites_are_hosts_without_port_or_case() {
        assert_eq!(
            site_of("http://localhost:5173/a").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            site_of("https://GitHub.com/x").as_deref(),
            Some("github.com")
        );
        assert_eq!(site_of("file:///C:/site/index.html"), None);
        assert_eq!(site_of("about:blank"), None);
    }

    #[test]
    fn history_keeps_no_secrets_and_no_shares() {
        assert_eq!(
            history_url("https://user:secret@example.com/a?b=1#section").as_deref(),
            Some("https://example.com/a?b=1")
        );
        assert_eq!(history_url("file://server/share/index.html"), None);
        assert!(!is_recordable("file://server/share/index.html"));
        assert!(!is_recordable("file:///C:/reports/folder.html/capture.pdf"));
        assert!(is_recordable("file:///C:/site/INDEX.HTM"));
        let long = format!("https://example.com/{}", "a".repeat(MAX_HISTORY_TEXT));
        assert_eq!(history_url(&long), None);
    }

    #[test]
    fn pages_without_a_title_have_none_in_the_history() {
        let url = "http://localhost:5173/";
        assert_eq!(history_title("", url), None);
        assert_eq!(history_title("localhost:5173/", url), None);
        assert_eq!(history_title("localhost:5173", url), None);
        assert_eq!(history_title(url, url), None);
        assert_eq!(history_title(" Todo ", url).as_deref(), Some("Todo"));
        let long = "t".repeat(MAX_HISTORY_TEXT + 10);
        assert_eq!(
            history_title(&long, url).map(|title| title.len()),
            Some(MAX_HISTORY_TEXT)
        );
    }
}
