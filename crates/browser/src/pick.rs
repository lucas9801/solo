//! Picking elements on a page to comment on: the selector for a picked element,
//! and what the page reports about it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer};
use solo_actions::agent_terminal::PageSource;

/// One element of the page's DOM, as the pick script reports it: enough to
/// build a selector and check that it matches only the picked element.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct DomNode {
    #[serde(rename = "t")]
    pub tag: String,
    #[serde(rename = "i", default)]
    pub id: Option<String>,
    #[serde(rename = "d", default)]
    pub test_id: Option<String>,
    #[serde(rename = "c", default)]
    pub classes: Vec<String>,
    #[serde(rename = "k", default)]
    pub children: Vec<DomNode>,
}

/// A selector made of compound selectors joined by `>`.
#[derive(Clone, Debug, Default, PartialEq)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    test_id: Option<String>,
    classes: Vec<String>,
    nth_child: Option<usize>,
}

impl Compound {
    fn matches(&self, node: &DomNode, index_in_parent: usize) -> bool {
        self.tag.as_ref().is_none_or(|tag| *tag == node.tag)
            && self
                .id
                .as_ref()
                .is_none_or(|id| node.id.as_ref() == Some(id))
            && self
                .test_id
                .as_ref()
                .is_none_or(|test_id| node.test_id.as_ref() == Some(test_id))
            && self
                .classes
                .iter()
                .all(|class| node.classes.contains(class))
            && self.nth_child.is_none_or(|nth| nth == index_in_parent + 1)
    }

    fn to_css(&self) -> String {
        let mut css = self.tag.clone().unwrap_or_default();
        if let Some(id) = &self.id {
            css.push('#');
            css.push_str(&css_escape(id));
        }
        if let Some(test_id) = &self.test_id {
            css.push_str(&format!(
                "[data-testid=\"{}\"]",
                test_id.replace('"', "\\\"")
            ));
        }
        for class in &self.classes {
            css.push('.');
            css.push_str(&css_escape(class));
        }
        if let Some(nth) = self.nth_child {
            css.push_str(&format!(":nth-child({nth})"));
        }
        if css.is_empty() { "*".to_string() } else { css }
    }
}

fn css_escape(identifier: &str) -> String {
    let mut escaped = String::new();
    for (index, character) in identifier.chars().enumerate() {
        let plain = character.is_ascii_alphanumeric()
            || character == '-'
            || character == '_'
            || !character.is_ascii();
        if plain && !(index == 0 && character.is_ascii_digit()) {
            escaped.push(character);
        } else if character.is_ascii_digit() {
            escaped.push_str(&format!("\\{:x} ", character as u32));
        } else {
            escaped.push('\\');
            escaped.push(character);
        }
    }
    escaped
}

/// Counts the elements of `root`'s tree that `chain` (outermost first, joined
/// by child combinators) matches.
fn count_matches(root: &DomNode, chain: &[Compound]) -> usize {
    fn walk<'a>(
        node: &'a DomNode,
        index: usize,
        ancestors: &mut Vec<(&'a DomNode, usize)>,
        chain: &[Compound],
        count: &mut usize,
    ) {
        if chain_matches(node, index, ancestors, chain) {
            *count += 1;
        }
        ancestors.push((node, index));
        for (child_index, child) in node.children.iter().enumerate() {
            walk(child, child_index, ancestors, chain, count);
        }
        ancestors.pop();
    }
    let mut count = 0;
    walk(root, 0, &mut Vec::new(), chain, &mut count);
    count
}

fn chain_matches(
    node: &DomNode,
    index: usize,
    ancestors: &[(&DomNode, usize)],
    chain: &[Compound],
) -> bool {
    let Some((last, rest)) = chain.split_last() else {
        return false;
    };
    if !last.matches(node, index) {
        return false;
    }
    match ancestors.split_last() {
        _ if rest.is_empty() => true,
        Some(((parent, parent_index), above)) => chain_matches(parent, *parent_index, above, rest),
        None => false,
    }
}

/// Classes worth naming in a selector: not generated-looking ones (CSS modules,
/// styled-components hashes) and not Tailwind's utility syntax.
fn useful_class(class: &str) -> bool {
    !class.is_empty()
        && class.len() <= 32
        && !class.contains([':', '[', ']', '/', '(', ')', '.', '%', '!'])
        && !(class.len() >= 6
            && class.chars().filter(|c| c.is_ascii_digit()).count() * 3 >= class.len())
}

/// The plain compound for a node: the tag plus up to `max_classes` classes.
fn simple_compound(node: &DomNode, max_classes: usize) -> Compound {
    Compound {
        tag: Some(node.tag.clone()),
        classes: node
            .classes
            .iter()
            .filter(|class| useful_class(class))
            .take(max_classes)
            .cloned()
            .collect(),
        ..Default::default()
    }
}

/// A short selector that matches only the element at `path` (child indices
/// from `root`): its id, its `data-testid`, its tag and classes, and failing
/// those, a chain of parents with `:nth-child`.
pub fn unique_selector(root: &DomNode, path: &[usize]) -> Option<String> {
    let mut nodes = vec![(root, 0usize)];
    for &index in path {
        let parent = nodes.last()?.0;
        nodes.push((parent.children.get(index)?, index));
    }
    let chain = selector_chain(root, &nodes)?;
    Some(
        chain
            .iter()
            .map(Compound::to_css)
            .collect::<Vec<_>>()
            .join(" > "),
    )
}

fn selector_chain(root: &DomNode, nodes: &[(&DomNode, usize)]) -> Option<Vec<Compound>> {
    let (node, index) = *nodes.last()?;
    let unique = |chain: &[Compound]| count_matches(root, chain) == 1;

    if let Some(id) = node.id.as_ref().filter(|id| !id.is_empty()) {
        let compound = Compound {
            id: Some(id.clone()),
            ..Default::default()
        };
        if unique(std::slice::from_ref(&compound)) {
            return Some(vec![compound]);
        }
    }
    if let Some(test_id) = node.test_id.as_ref().filter(|id| !id.is_empty()) {
        let compound = Compound {
            test_id: Some(test_id.clone()),
            ..Default::default()
        };
        if unique(std::slice::from_ref(&compound)) {
            return Some(vec![compound]);
        }
    }
    for max_classes in 0..=3 {
        let compound = simple_compound(node, max_classes);
        if max_classes > 0 && compound.classes.len() < max_classes {
            break;
        }
        if unique(std::slice::from_ref(&compound)) {
            return Some(vec![compound]);
        }
    }

    // Not unique alone: under its parent's selector, by class, then by position.
    if nodes.len() < 2 {
        return Some(vec![simple_compound(node, 0)]);
    }
    let parent_chain = selector_chain(root, &nodes[..nodes.len() - 1])?;
    let mut compound = simple_compound(node, 2);
    let mut chain = parent_chain.clone();
    chain.push(compound.clone());
    if unique(&chain) {
        return Some(chain);
    }
    compound.nth_child = Some(index + 1);
    compound.classes.clear();
    let mut chain = parent_chain;
    chain.push(compound);
    Some(chain)
}

/// What the pick script reports about a picked element.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct PickedElement {
    /// Child indices from `<html>` to the element.
    pub path: Vec<usize>,
    /// The element's visible text, collapsed.
    pub text: String,
    pub html: String,
    /// `name value` pairs of computed styles worth telling the agent.
    pub styles: Vec<(String, String)>,
    /// The element's box in CSS pixels, relative to the viewport.
    pub rect: PickRect,
    /// How far the page is scrolled, to turn `rect` into document coordinates.
    #[serde(rename = "scrollX", default)]
    pub scroll_x: f64,
    #[serde(rename = "scrollY", default)]
    pub scroll_y: f64,
    pub document: DomNode,
    /// Where the page's development build says the element comes from. A
    /// report that doesn't parse is dropped, not the whole pick.
    #[serde(default, deserialize_with = "lenient_source")]
    pub source: Option<ReportedSource>,
}

/// The source location of an element, as the page reports it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ReportedSource {
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub column: Option<u32>,
    #[serde(default)]
    pub component: Option<String>,
}

fn lenient_source<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ReportedSource>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<ReportedSource>(value)
        .ok()
        .filter(|source| !source.file.trim().is_empty()))
}

/// The pick script with its source-location code spliced in.
pub fn script() -> String {
    include_str!("pick.js").replace("// @@SOURCE@@", include_str!("pick_source.js"))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// The path part of what a page calls a file: a served URL, a `file:` URL, a
/// dev server's `/@fs/` path or a plain path, with `/` separators.
fn source_path(raw: &str) -> String {
    let mut path = raw.trim().to_string();
    if let Some((scheme, rest)) = path.split_once("://") {
        path = if scheme.eq_ignore_ascii_case("file") {
            rest.to_string()
        } else {
            // Drops the host; `webpack://app/./src/a.js` has one too.
            rest.find('/')
                .map(|slash| rest[slash..].to_string())
                .unwrap_or_default()
        };
        if let Some(end) = path.find(['?', '#']) {
            path.truncate(end);
        }
        path = percent_decode(&path);
    }
    let mut path = path.replace('\\', "/");
    if let Some(rest) = path.strip_prefix("/@fs/") {
        path = if has_drive(rest) {
            rest.to_string()
        } else {
            format!("/{rest}")
        };
    }
    if path.starts_with('/') && has_drive(&path[1..]) {
        path.remove(0);
    }
    path
}

fn strip_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let root = root.trim_end_matches('/');
    let head = path.get(..root.len())?;
    let same = if has_drive(root) {
        head.eq_ignore_ascii_case(root)
    } else {
        head == root
    };
    let rest = path.get(root.len()..)?.strip_prefix('/')?;
    (same && !rest.is_empty()).then_some(rest)
}

/// The project-relative name for a file the page reported, and where it is on
/// disk. A path inside one of the project's folders becomes relative to it; a
/// served path (`/src/App.tsx`) or a relative one is looked for under each
/// folder; anything else stays as the page wrote it.
pub fn resolve_source(
    reported: &ReportedSource,
    roots: &[PathBuf],
    exists: &dyn Fn(&Path) -> bool,
) -> PageSource {
    let path = source_path(&reported.file);
    let roots: Vec<String> = roots
        .iter()
        .map(|root| root.to_string_lossy().replace('\\', "/"))
        .collect();
    let (file, abs_path) = if path.starts_with('/') || has_drive(&path) {
        let inside = roots
            .iter()
            .find_map(|root| strip_root(&path, root).map(|rest| (root, rest)));
        if let Some((root, rest)) = inside {
            (rest.to_string(), Some(Path::new(root).join(rest)))
        } else {
            let served = path.trim_start_matches('/');
            let under_root = roots
                .iter()
                .map(|root| Path::new(root).join(served))
                .find(|candidate| !has_drive(&path) && exists(candidate));
            match under_root {
                Some(found) => (served.to_string(), Some(found)),
                None if exists(Path::new(&path)) => (path.clone(), Some(PathBuf::from(&path))),
                None if has_drive(&path) => (path.clone(), None),
                None => (served.to_string(), None),
            }
        }
    } else {
        let relative = path.trim_start_matches("./").to_string();
        let found = roots
            .iter()
            .map(|root| Path::new(root).join(&relative))
            .find(|candidate| exists(candidate));
        (relative, found)
    };
    PageSource {
        file,
        abs_path,
        line: reported.line,
        column: reported.column,
        component: reported
            .component
            .clone()
            .filter(|component| !component.trim().is_empty()),
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
pub struct PickRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// HTML longer than this is cut, with an ellipsis.
pub const MAX_HTML_LEN: usize = 1024;

pub fn truncate_html(html: &str) -> String {
    let html = html.trim();
    if html.len() <= MAX_HTML_LEN {
        return html.to_string();
    }
    let mut end = MAX_HTML_LEN;
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &html[..end])
}

/// The first `count` characters of `text` with whitespace collapsed.
pub fn short_text(text: &str, count: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = collapsed.chars().take(count).collect();
    if collapsed.chars().count() > count {
        short.push('…');
    }
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(file: &str) -> ReportedSource {
        ReportedSource {
            file: file.into(),
            line: Some(24),
            column: Some(7),
            component: Some("TodoItem".into()),
        }
    }

    fn resolve(file: &str, existing: &[&str]) -> PageSource {
        let roots = [PathBuf::from(r"E:\demo\app"), PathBuf::from("/srv/other")];
        let existing: Vec<PathBuf> = existing.iter().map(PathBuf::from).collect();
        resolve_source(&reported(file), &roots, &|path| {
            existing.iter().any(|candidate| candidate == path)
        })
    }

    #[test]
    fn absolute_paths_in_the_project_become_relative() {
        let source = resolve("E:/demo/app/src/components/TodoItem.tsx", &[]);
        assert_eq!(source.file, "src/components/TodoItem.tsx");
        assert_eq!(
            source.abs_path,
            Some(Path::new("E:/demo/app").join("src/components/TodoItem.tsx"))
        );
        assert_eq!(source.location(), "src/components/TodoItem.tsx:24");
        assert_eq!(source.component.as_deref(), Some("TodoItem"));
        // A drive letter's case and a Vite `/@fs/` prefix don't matter.
        assert_eq!(
            resolve("/@fs/e:/demo/app/src/App.vue", &[]).file,
            "src/App.vue"
        );
        assert_eq!(
            resolve("file:///E:/demo/app/src/My%20File.svelte", &[]).file,
            "src/My File.svelte"
        );
    }

    #[test]
    fn served_paths_are_looked_for_under_the_project() {
        let found = resolve(
            "http://localhost:5173/src/App.tsx?t=17",
            &["E:/demo/app/src/App.tsx"],
        );
        assert_eq!(found.file, "src/App.tsx");
        assert_eq!(
            found.abs_path,
            Some(PathBuf::from("E:/demo/app/src/App.tsx"))
        );
        let missing = resolve("/src/App.tsx", &[]);
        assert_eq!(missing.file, "src/App.tsx");
        assert_eq!(missing.abs_path, None);
        let relative = resolve("./src/lib/Row.svelte", &["E:/demo/app/src/lib/Row.svelte"]);
        assert_eq!(relative.file, "src/lib/Row.svelte");
        assert!(relative.abs_path.is_some());
    }

    #[test]
    fn files_outside_the_project_stay_as_written() {
        let outside = resolve(r"D:\elsewhere\lib\Row.tsx", &[]);
        assert_eq!(outside.file, "D:/elsewhere/lib/Row.tsx");
        assert_eq!(outside.abs_path, None);
        let neighbour = resolve("E:/demo/app2/src/a.tsx", &[]);
        assert_eq!(neighbour.file, "E:/demo/app2/src/a.tsx");
        let on_disk = resolve("D:/elsewhere/Row.tsx", &["D:/elsewhere/Row.tsx"]);
        assert_eq!(on_disk.file, "D:/elsewhere/Row.tsx");
        assert!(on_disk.abs_path.is_some());
    }

    #[test]
    fn a_bad_source_report_does_not_lose_the_pick() {
        let pick = |source: &str| {
            let json = format!(
                r#"{{"path":[1],"text":"hi","html":"<p>","styles":[],"rect":{{"x":0,"y":0,"width":1,"height":1}},"document":{{"t":"html"}}{source}}}"#
            );
            serde_json::from_str::<PickedElement>(&json)
        };
        let good = pick(r#","source":{"file":"src/A.tsx","line":3,"component":"A"}"#).unwrap();
        assert_eq!(good.source.unwrap().line, Some(3));
        assert_eq!(pick("").unwrap().source, None);
        assert_eq!(pick(r#","source":{"file":5}"#).unwrap().source, None);
        assert_eq!(
            pick(r#","source":{"file":"x","line":"nine"}"#)
                .unwrap()
                .source,
            None
        );
        assert_eq!(pick(r#","source":{"file":"  "}"#).unwrap().source, None);
        assert_eq!(pick(r#","source":"src/A.tsx""#).unwrap().source, None);
    }

    /// Runs the JavaScript side's tests (test_data/pick_source.test.js) when
    /// node is installed.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test blocking on node is fine")]
    fn source_lookup_script_tests_pass() {
        let tests = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join("pick_source.test.js");
        let Ok(output) = std::process::Command::new("node")
            .arg("--test")
            .arg(&tests)
            .output()
        else {
            eprintln!("node isn't installed: skipped {}", tests.display());
            return;
        };
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn the_script_has_the_source_code_spliced_in() {
        let script = script();
        assert!(!script.contains("@@SOURCE@@"));
        assert!(script.contains("soloPickSource.resolve("));
        assert!(script.contains("const soloPickSource"));
    }

    fn node(tag: &str) -> DomNode {
        DomNode {
            tag: tag.into(),
            ..Default::default()
        }
    }

    fn with_classes(tag: &str, classes: &[&str]) -> DomNode {
        DomNode {
            tag: tag.into(),
            classes: classes.iter().map(|class| class.to_string()).collect(),
            ..Default::default()
        }
    }

    fn page(body_children: Vec<DomNode>) -> DomNode {
        DomNode {
            tag: "html".into(),
            children: vec![
                node("head"),
                DomNode {
                    tag: "body".into(),
                    children: body_children,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn prefers_a_unique_id() {
        let mut button = with_classes("button", &["save"]);
        button.id = Some("save-button".into());
        let root = page(vec![button, with_classes("button", &["save"])]);
        assert_eq!(
            unique_selector(&root, &[1, 0]).as_deref(),
            Some("#save-button")
        );
    }

    #[test]
    fn uses_test_id_when_there_is_no_id() {
        let mut field = node("input");
        field.test_id = Some("email".into());
        let root = page(vec![node("input"), field]);
        assert_eq!(
            unique_selector(&root, &[1, 1]).as_deref(),
            Some("[data-testid=\"email\"]")
        );
    }

    #[test]
    fn uses_tag_and_classes() {
        let root = page(vec![
            with_classes("h2", &["title"]),
            with_classes("button", &["btn"]),
            with_classes("button", &["btn", "save"]),
        ]);
        assert_eq!(unique_selector(&root, &[1, 0]).as_deref(), Some("h2"));
        assert_eq!(
            unique_selector(&root, &[1, 2]).as_deref(),
            Some("button.btn.save")
        );
    }

    #[test]
    fn falls_back_to_nth_child() {
        let list = DomNode {
            tag: "ul".into(),
            classes: vec!["menu".into()],
            children: vec![node("li"), node("li"), node("li")],
            ..Default::default()
        };
        let root = page(vec![list, with_classes("ul", &["other"])]);
        assert_eq!(
            unique_selector(&root, &[1, 0, 1]).as_deref(),
            Some("ul.menu > li:nth-child(2)")
        );
    }

    #[test]
    fn duplicated_ids_and_generated_classes_are_skipped() {
        let mut first = with_classes("div", &["css-1x2y3z4", "card"]);
        first.id = Some("dup".into());
        let mut second = with_classes("div", &["css-9a8b7c6"]);
        second.id = Some("dup".into());
        let root = page(vec![first, second]);
        assert_eq!(unique_selector(&root, &[1, 0]).as_deref(), Some("div.card"));
    }

    #[test]
    fn escapes_identifiers() {
        let mut item = node("div");
        item.id = Some("1st:item".into());
        let root = page(vec![item]);
        assert_eq!(
            unique_selector(&root, &[1, 0]).as_deref(),
            Some("#\\31 st\\:item")
        );
    }

    #[test]
    fn html_is_cut_at_about_a_kilobyte() {
        assert_eq!(truncate_html(" <b>hi</b> "), "<b>hi</b>");
        let long = format!("<p>{}</p>", "字".repeat(600));
        let cut = truncate_html(&long);
        assert!(cut.ends_with('…'));
        assert!(cut.len() <= MAX_HTML_LEN + '…'.len_utf8());
    }

    #[test]
    fn short_text_collapses_whitespace() {
        assert_eq!(short_text("  账户\n  设置 ", 20), "账户 设置");
        assert_eq!(short_text("abcdefghij", 4), "abcd…");
    }
}
