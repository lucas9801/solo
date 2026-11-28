//! SOLO: the text side of pending changes: what the user last accepted of a
//! file an agent changed, against the file now (G59).
//!
//! The rules come from the agent panel's action log
//! (`crates/action_log/src/action_log.rs`): someone else's edits that don't
//! touch the pending ones are taken into the accepted version
//! (`apply_non_conflicting_edits`), and pending edits the user committed are
//! accepted (`keep_committed_edits`). Here they work on whole texts, by line.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use collections::HashMap;
use serde::{Deserialize, Serialize};

use super::diagnostics::TurnDiagnostics;
use super::snapshot::{
    ChangedFile, FileChange, LargeFile, MAX_UNTRACKED_FILE_BYTES, SnapshotStore, TreeId,
};

/// A version of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Version {
    /// There's no file.
    Absent,
    /// Text, normalized (see [`normalized_text`]).
    Text(Arc<str>),
    /// Not text (or too big to show): by its blob's id.
    Binary(String),
}

impl Version {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Version::Text(text) => Some(text),
            Version::Absent => Some(""),
            Version::Binary(_) => None,
        }
    }

    /// A version from a file's contents.
    pub(crate) fn from_bytes(bytes: Vec<u8>, blob: impl FnOnce() -> Option<String>) -> Version {
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => Version::Text(normalized_text(text).into()),
            _ => match blob() {
                Some(blob) => Version::Binary(blob),
                None => Version::Binary(String::new()),
            },
        }
    }
}

/// What a terminal's agent changed in a file that the user hasn't accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingFile {
    /// What the user last accepted.
    pub accepted: Version,
    /// The file as the agent, or the review, last left it: what changed
    /// from there on is someone else's.
    pub left: Version,
    /// The first turn that changed it since it was accepted: `0` for one of
    /// an earlier session.
    pub first_turn: usize,
    /// When that turn started, if known.
    pub since: Option<SystemTime>,
    /// What changed while Solo was closed, in a terminal that kept running:
    /// the file as it was last recorded, and as Solo found it again. Its
    /// agent's, as far as can be told (G59).
    pub while_closed: Option<(Version, Version)>,
}

/// The turn number that stands for "while Solo was closed".
pub(crate) const WHILE_CLOSED: usize = usize::MAX;

impl PendingFile {
    /// Whether it has nothing pending as it was last left.
    pub(crate) fn is_accepted(&self) -> bool {
        self.accepted == self.left
    }
}

/// `accepted` with someone else's edits from `left` to `current` that don't
/// touch the pending ones (see [`apply_non_conflicting`]).
pub(crate) fn rebase(accepted: &Version, left: &Version, current: &Version) -> Version {
    if left == current {
        return accepted.clone();
    }
    if accepted == left {
        return current.clone();
    }
    match (accepted.text(), left.text(), current.text()) {
        (Some(accepted_text), Some(left), Some(current_text)) => {
            let rebased = apply_non_conflicting(accepted_text, left, current_text);
            text_version(rebased, accepted, current)
        }
        _ => accepted.clone(),
    }
}

/// [`keep_committed`] of versions; `committed` is `None` outside a
/// repository.
pub(crate) fn keep_committed_version(
    accepted: &Version,
    current: &Version,
    committed: Option<&Version>,
) -> Version {
    let Some(committed) = committed else {
        return accepted.clone();
    };
    if accepted == current || committed == accepted {
        return accepted.clone();
    }
    if committed == current {
        return current.clone();
    }
    match (accepted.text(), current.text(), committed.text()) {
        (Some(accepted_text), Some(current_text), Some(committed_text))
            if !matches!(accepted, Version::Absent) && !matches!(current, Version::Absent) =>
        {
            text_version(
                keep_committed(accepted_text, current_text, committed_text),
                accepted,
                current,
            )
        }
        _ => accepted.clone(),
    }
}

/// [`auto_keep`] of versions; `turn` is the turn's before and after, if it
/// changed the file.
pub(crate) fn auto_keep_version(
    accepted: &Version,
    current: &Version,
    turn: Option<(&Version, &Version)>,
) -> Version {
    let Some((before, after)) = turn else {
        return current.clone();
    };
    match (accepted.text(), current.text(), before.text(), after.text()) {
        (Some(accepted_text), Some(current_text), Some(before), Some(after))
            if !matches!(accepted, Version::Absent) && !matches!(current, Version::Absent) =>
        {
            text_version(
                auto_keep(accepted_text, current_text, Some((before, after))),
                accepted,
                current,
            )
        }
        // A created or deleted file is one edit, which the turn touched.
        _ => accepted.clone(),
    }
}

/// The version of a merged text: `accepted` or `current` when it's one of
/// them, so an absent file stays absent.
fn text_version(text: String, accepted: &Version, current: &Version) -> Version {
    if accepted.text() == Some(text.as_str()) {
        accepted.clone()
    } else if current.text() == Some(text.as_str()) {
        current.clone()
    } else {
        Version::Text(text.into())
    }
}

/// The versions of the objects named (`<tree>:<path>`, `HEAD:<path>`).
pub(crate) fn load_versions(store: &SnapshotStore, objects: &[String]) -> Result<Vec<Version>> {
    let ids = store.object_ids(objects)?;
    let present: Vec<String> = objects
        .iter()
        .zip(&ids)
        .filter(|(_, id)| id.is_some())
        .map(|(object, _)| object.clone())
        .collect();
    let mut contents = store.objects_contents(&present)?.into_iter();
    Ok(ids
        .into_iter()
        .map(|id| match id {
            None => Version::Absent,
            Some(id) => match contents.next().flatten() {
                Some(bytes) => Version::from_bytes(bytes, || Some(id)),
                None => Version::Binary(id),
            },
        })
        .collect())
}

/// The version of the file at `abs_path` now. A file over the size
/// snapshots take (see `MAX_UNTRACKED_FILE_BYTES`) isn't read: its version
/// is unknown. A file that isn't text is stored for its blob's id, once
/// for as long as its size and time are the same.
pub(crate) fn current_version(store: &SnapshotStore, abs_path: &Path) -> Version {
    let metadata = match std::fs::metadata(abs_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Version::Absent,
        // Can't be read now (in use, say): unknown, so not something else.
        Err(_) => return Version::Binary(String::new()),
    };
    if metadata.len() > MAX_UNTRACKED_FILE_BYTES {
        return Version::Binary(String::new());
    }
    let bytes = match std::fs::read(abs_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Version::Absent,
        Err(_) => return Version::Binary(String::new()),
    };
    let stamp = (metadata.len(), metadata.modified().ok());
    Version::from_bytes(bytes, || {
        let mut hashed = BINARY_HASHES.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((size, modified, id)) = hashed.get(abs_path)
            && (*size, *modified) == stamp
        {
            return Some(id.clone());
        }
        drop(hashed);
        let id = store.hash_files(&[abs_path.to_path_buf()]).pop().flatten()?;
        hashed = BINARY_HASHES.lock().unwrap_or_else(|error| error.into_inner());
        if hashed.len() >= MAX_BINARY_HASHES {
            hashed.clear();
        }
        hashed.insert(abs_path.to_path_buf(), (stamp.0, stamp.1, id.clone()));
        Some(id)
    })
}

/// The blob ids of files that aren't text, by path, with the size and time
/// they had: not hashed again while those are the same.
static BINARY_HASHES: LazyLock<Mutex<HashMap<PathBuf, (u64, Option<SystemTime>, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::default()));
const MAX_BINARY_HASHES: usize = 10_000;
/// What a turn's end does to a terminal's pending changes.
pub(crate) struct TurnEnd {
    pub store: Arc<SnapshotStore>,
    pub before: TreeId,
    pub after: TreeId,
    pub number: usize,
    pub started_at: SystemTime,
    /// The files the agent changed in the turn.
    pub changed: Vec<ChangedFile>,
    /// Whether what earlier turns left pending is accepted now (see
    /// [`auto_keep`]): not while the review is open.
    pub auto_keep: bool,
    /// The files the review changed while the turn was under way: what
    /// changed in them from before the turn includes the review's change,
    /// not someone else's to take in.
    /// With each, the file as the review left it (also when that left it
    /// with nothing pending).
    pub reviewed: BTreeMap<String, PendingFile>,
}

/// The pending changes after `turn`: the files it changed are pending (from
/// before it, if they weren't); what changed between turns and doesn't
/// touch what's pending, and what was committed, is accepted; and with
/// `auto_keep`, what only earlier turns changed.
pub(crate) fn end_turn(
    files: &BTreeMap<String, PendingFile>,
    turn: &TurnEnd,
) -> Result<BTreeMap<String, PendingFile>> {
    let mut paths: Vec<&str> = files.keys().map(String::as_str).collect();
    for file in &turn.changed {
        if !files.contains_key(&file.path) {
            paths.push(&file.path);
        }
    }
    let repository = turn.store.is_repository();
    let mut objects = Vec::new();
    for path in &paths {
        objects.push(format!("{}:{path}", turn.before));
        objects.push(format!("{}:{path}", turn.after));
        if repository {
            objects.push(format!("HEAD:{path}"));
        }
    }
    let mut versions = load_versions(&turn.store, &objects)
        .context("reading the turn's files")?
        .into_iter();
    let mut result = BTreeMap::new();
    for path in paths {
        let (Some(before), Some(after)) = (versions.next(), versions.next()) else {
            break;
        };
        let committed = if repository { versions.next() } else { None };
        let changed = turn.changed.iter().any(|file| file.path == path);
        // A file the review accepted or rejected whole during the turn has
        // nothing pending, but isn't new: it's as the review left it.
        let known = files
            .get(path)
            .or_else(|| turn.reviewed.get(path).filter(|_| changed));
        let mut file = match known {
            Some(file) if changed && turn.reviewed.contains_key(path) => PendingFile {
                left: after.clone(),
                ..file.clone()
            },
            Some(file) if changed => PendingFile {
                accepted: rebase(&file.accepted, &file.left, &before),
                left: after.clone(),
                ..file.clone()
            },
            Some(file) => PendingFile {
                accepted: rebase(&file.accepted, &file.left, &after),
                left: after.clone(),
                ..file.clone()
            },
            None => PendingFile {
                accepted: before.clone(),
                left: after.clone(),
                first_turn: turn.number,
                since: Some(turn.started_at),
                while_closed: None,
            },
        };
        file.accepted = keep_committed_version(&file.accepted, &after, committed.as_ref());
        if turn.auto_keep {
            file.accepted =
                auto_keep_version(&file.accepted, &after, changed.then_some((&before, &after)));
        }
        if !file.is_accepted() {
            result.insert(path.to_string(), file);
        }
    }
    Ok(result)
}

/// The pending changes with, if `take_in`, what the user did since they were
/// last left (on disk): edits that don't touch pending ones, and those
/// committed, are accepted. `locked` files (the agent is changing them) are
/// left as they are. With them, the files that differ from what's accepted.
pub(crate) fn reconcile(
    store: &SnapshotStore,
    files: &BTreeMap<String, PendingFile>,
    locked: &BTreeSet<String>,
    take_in: bool,
) -> (BTreeMap<String, PendingFile>, BTreeSet<String>) {
    let repository = store.is_repository();
    let paths: Vec<&String> = files.keys().collect();
    let committed: Vec<Version> = if repository && take_in {
        let objects: Vec<String> = paths.iter().map(|path| format!("HEAD:{path}")).collect();
        load_versions(store, &objects).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut result = BTreeMap::new();
    let mut pending = BTreeSet::new();
    for (ix, path) in paths.into_iter().enumerate() {
        let file = &files[path];
        if locked.contains(path) {
            pending.insert(path.clone());
            result.insert(path.clone(), file.clone());
            continue;
        }
        let current = current_version(store, &store.abs_path(path));
        if !take_in {
            if file.accepted != current {
                pending.insert(path.clone());
            }
            result.insert(path.clone(), file.clone());
            continue;
        }
        let accepted = rebase(&file.accepted, &file.left, &current);
        let accepted = keep_committed_version(&accepted, &current, committed.get(ix));
        let file = PendingFile {
            accepted,
            left: current.clone(),
            ..file.clone()
        };
        if file.accepted != current {
            pending.insert(path.clone());
        }
        if !file.is_accepted() {
            result.insert(path.clone(), file);
        }
    }
    (result, pending)
}

/// The pending changes with what only turns before the last finished one
/// changed accepted, as that turn's end does (see [`end_turn`]); `last` is
/// that turn's before and after and the files it changed, if it changed
/// any. What the user did since the files were last left is taken in
/// first. `locked` files are left as they are.
pub(crate) fn auto_keep_now(
    store: &SnapshotStore,
    files: &BTreeMap<String, PendingFile>,
    locked: &BTreeSet<String>,
    last: Option<&(TreeId, TreeId, Vec<ChangedFile>)>,
) -> Result<BTreeMap<String, PendingFile>> {
    let paths: Vec<&String> = files.keys().collect();
    let mut objects = Vec::new();
    if let Some((before, after, _)) = last {
        for path in &paths {
            objects.push(format!("{before}:{path}"));
            objects.push(format!("{after}:{path}"));
        }
    }
    let mut turn_versions = load_versions(store, &objects)?.into_iter();
    let mut result = BTreeMap::new();
    for path in paths {
        let file = &files[path];
        let turn = last.map(|_| (turn_versions.next(), turn_versions.next()));
        if locked.contains(path) {
            result.insert(path.clone(), file.clone());
            continue;
        }
        let current = current_version(store, &store.abs_path(path));
        let accepted = rebase(&file.accepted, &file.left, &current);
        let changed_by_last =
            last.is_some_and(|(_, _, changed)| changed.iter().any(|file| file.path == *path));
        let accepted = match turn {
            Some((Some(before), Some(after))) if changed_by_last => {
                auto_keep_version(&accepted, &current, Some((&before, &after)))
            }
            _ => auto_keep_version(&accepted, &current, None),
        };
        let file = PendingFile {
            accepted,
            left: current,
            ..file.clone()
        };
        if !file.is_accepted() {
            result.insert(path.clone(), file);
        }
    }
    Ok(result)
}

/// The pending files a turn's end made (`files`, from `input`), with what
/// the review changed meanwhile (`current` differs from `input`) in files
/// the turn didn't change: as the review left them.
pub(crate) fn keep_review_changes(
    input: &BTreeMap<String, PendingFile>,
    current: &BTreeMap<String, PendingFile>,
    changed: &[String],
    mut files: BTreeMap<String, PendingFile>,
) -> BTreeMap<String, PendingFile> {
    let paths: BTreeSet<&String> = input.keys().chain(current.keys()).collect();
    for path in paths {
        if changed.contains(path) || input.get(path) == current.get(path) {
            continue;
        }
        match current.get(path) {
            Some(file) => {
                files.insert(path.clone(), file.clone());
            }
            None => {
                files.remove(path);
            }
        }
    }
    files
}

/// SOLO: A hunk the user rejected, for the message to the agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Rejection {
    /// Relative to the agent's working directory when it's in there.
    pub path: String,
    /// From 1, in the file as rejecting left it; empty for lines that
    /// rejecting removed (at the line now there); None for a whole file.
    pub lines: Option<Range<u32>>,
}

/// A review comment on lines of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewComment {
    /// Relative to the agent's working directory when it's in there.
    pub path: String,
    /// From 1.
    pub lines: std::ops::RangeInclusive<u32>,
    pub code: String,
    pub comment: String,
}

/// SOLO: What the review has for the agent that isn't sent yet: kept with
/// the pending changes, so it's still there when the review page is opened
/// again, or after a restart, until it's sent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Unsent {
    #[serde(default)]
    pub rejected: Vec<Rejection>,
    #[serde(default)]
    pub comments: Vec<ReviewComment>,
}

impl Unsent {
    pub(crate) fn is_empty(&self) -> bool {
        self.rejected.is_empty() && self.comments.is_empty()
    }
}

/// SOLO: A finished turn, recorded with the pending changes of its folder,
/// so the review still has it after a restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct RecordedTurn {
    pub number: usize,
    /// Milliseconds since the epoch.
    pub started_at: i64,
    pub directory: PathBuf,
    #[serde(default)]
    pub prompt: Option<String>,
    pub before: TreeId,
    pub after: TreeId,
    #[serde(default)]
    pub before_large: Vec<LargeFile>,
    #[serde(default)]
    pub changed: Vec<ChangedFile>,
    #[serde(default)]
    pub attributed: bool,
    #[serde(default)]
    pub others: Vec<ChangedFile>,
    #[serde(default)]
    pub edited_before_snapshot: Vec<PathBuf>,
    #[serde(default)]
    pub diagnostics: Option<TurnDiagnostics>,
    #[serde(default)]
    pub large_files: Vec<String>,
    /// SOLO: The files the agent created (see `AgentTurn::created`).
    #[serde(default)]
    pub created: Vec<String>,
    /// SOLO: Whether the turn was recorded file by file (see
    /// `AgentTurn::recorded`).
    #[serde(default)]
    pub recorded: bool,
}

/// How a terminal's pending changes are recorded, to be there after a
/// restart (in the snapshot store; see `SnapshotStore::lock`).
#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    pub version: u32,
    /// Where the agent works.
    pub directory: PathBuf,
    /// Trees with the blobs below, which keep them; SOLO: and the turns'.
    pub trees: Vec<TreeId>,
    pub files: Vec<RecordedFile>,
    /// SOLO: The terminal's turns in this folder.
    #[serde(default)]
    pub turns: Vec<RecordedTurn>,
    #[serde(default)]
    pub unsent: Unsent,
    /// SOLO: Whether the folder is too big to snapshot, so what the agent
    /// edits is recorded file by file.
    #[serde(default)]
    pub recorded_by_file: bool,
    /// SOLO: The files the agent changed that nothing was recorded of before
    /// they changed: listed, with no diff.
    #[serde(default)]
    pub unrecorded: Vec<UnrecordedFile>,
    /// SOLO: Every file listed by name since: what a rollback to before a
    /// turn leaves alone, however the list above has been cleared since.
    #[serde(default)]
    pub unrecorded_history: Vec<UnrecordedFile>,
    /// SOLO: How many files listed by name were dropped for being too many.
    #[serde(default)]
    pub unrecorded_dropped: usize,
}

/// SOLO: A file the agent changed that nothing was kept of from before the
/// change, with the turn that changed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnrecordedFile {
    /// Relative to the work tree, with `/` separators.
    pub path: String,
    pub change: FileChange,
    /// The terminal's turn that changed it; `0` if that isn't known.
    #[serde(default)]
    pub turn: usize,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RecordedFile {
    pub path: String,
    pub accepted: Option<RecordedVersion>,
    pub left: Option<RecordedVersion>,
    /// Milliseconds since the epoch.
    pub since: Option<u64>,
    /// What changed while Solo was closed: from, and to (absent files are
    /// `None`).
    #[serde(default)]
    pub while_closed: Option<(Option<RecordedVersion>, Option<RecordedVersion>)>,
    /// SOLO: `PendingFile::first_turn`, among the record's turns.
    #[serde(default)]
    pub first_turn: usize,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RecordedVersion {
    pub blob: String,
    #[serde(default)]
    pub binary: bool,
}

/// Records `files` for the terminal `key`, SOLO: with its `turns` in the
/// folder and what the review hasn't sent the agent yet; or forgets it when
/// there are no files and nothing unsent. Returns the trees the record
/// keeps.
pub(crate) fn save(
    store: &SnapshotStore,
    key: &str,
    directory: &Path,
    files: &BTreeMap<String, PendingFile>,
    turns: &[RecordedTurn],
    unsent: &Unsent,
    unrecorded: &[UnrecordedFile],
    unrecorded_history: &[UnrecordedFile],
    unrecorded_dropped: usize,
) -> Result<Vec<TreeId>> {
    // A file's blob that's gone (collected before a record named it) is
    // stored again from the file, if it's still as it was.
    let binary: Vec<(&String, &String)> = files
        .iter()
        .flat_map(|(path, file)| [(path, &file.accepted), (path, &file.left)])
        .filter_map(|(path, version)| match version {
            Version::Binary(blob) if !blob.is_empty() => Some((path, blob)),
            _ => None,
        })
        .collect();
    if !binary.is_empty() {
        let blobs: Vec<String> = binary.iter().map(|(_, blob)| (*blob).clone()).collect();
        let present = store.object_ids(&blobs)?;
        let missing: Vec<PathBuf> = binary
            .iter()
            .zip(&present)
            .filter(|(_, present)| present.is_none())
            .map(|((path, _), _)| store.abs_path(path))
            .collect();
        if !missing.is_empty() {
            store.hash_files(&missing);
        }
    }
    let lock = store.lock()?;
    if files.is_empty() && unsent.is_empty() && unrecorded.is_empty() {
        lock.remove_record(key);
        return Ok(Vec::new());
    }
    // Each file's versions: accepted, left, and from and to while closed.
    let versions_of = |file: &PendingFile| -> [Option<Version>; 4] {
        let (from, to) = match &file.while_closed {
            Some((from, to)) => (Some(from.clone()), Some(to.clone())),
            None => (None, None),
        };
        [Some(file.accepted.clone()), Some(file.left.clone()), from, to]
    };
    let all: Vec<[Option<Version>; 4]> = files.values().map(versions_of).collect();
    let texts: Vec<&[u8]> = all
        .iter()
        .flatten()
        .flatten()
        .filter_map(|version| match version {
            Version::Text(text) => Some(text.as_bytes()),
            _ => None,
        })
        .collect();
    let mut blobs = lock.write_blobs(&texts)?.into_iter();
    let mut entries: [Vec<(String, String)>; 4] = Default::default();
    let mut recorded = Vec::new();
    for ((path, file), versions) in files.iter().zip(&all) {
        let mut out: [Option<RecordedVersion>; 4] = Default::default();
        for (kind, version) in versions.iter().enumerate() {
            let Some(version) = version else {
                continue;
            };
            let (blob, binary) = match version {
                Version::Absent => continue,
                Version::Text(_) => (blobs.next().context("a blob is missing")?, false),
                Version::Binary(blob) if blob.is_empty() => continue,
                Version::Binary(blob) => (blob.clone(), true),
            };
            entries[kind].push((path.clone(), blob.clone()));
            out[kind] = Some(RecordedVersion { blob, binary });
        }
        let [accepted, left, from, to] = out;
        recorded.push(RecordedFile {
            path: path.clone(),
            accepted,
            left,
            since: file.since.and_then(|since| {
                since
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .map(|since| since.as_millis() as u64)
            }),
            while_closed: file.while_closed.as_ref().map(|_| (from, to)),
            first_turn: file.first_turn,
        });
    }
    // One tree with a folder for each kind of version: one git index, not
    // one for each.
    let combined: Vec<(String, String)> = ["accepted", "left", "closed-from", "closed-to"]
        .iter()
        .zip(&entries)
        .flat_map(|(kind, entries)| {
            entries
                .iter()
                .map(move |(path, blob)| (format!("{kind}/{path}"), blob.clone()))
        })
        .collect();
    let mut trees = Vec::new();
    if !files.is_empty() {
        trees.push(lock.write_tree(&combined)?);
    }
    // SOLO: the turns' snapshots stay as long as the record names them.
    for turn in turns {
        for tree in [&turn.before, &turn.after] {
            if !trees.contains(tree) {
                trees.push(tree.clone());
            }
        }
    }
    let record = Record {
        version: 1,
        directory: directory.to_path_buf(),
        trees: trees.clone(),
        files: recorded,
        turns: turns.to_vec(),
        unsent: unsent.clone(),
        recorded_by_file: store.is_recorded(),
        unrecorded: unrecorded.to_vec(),
        unrecorded_history: unrecorded_history.to_vec(),
        unrecorded_dropped,
    };
    lock.write_record(key, &serde_json::to_vec(&record)?)?;
    let binary: Vec<String> = entries
        .iter()
        .flatten()
        .map(|(_, blob)| blob.clone())
        .collect();
    lock.recorded(&binary);
    Ok(trees)
}

/// The pending changes a record kept, with their versions read back.
pub(crate) fn load(
    store: &SnapshotStore,
    record: &Record,
) -> Result<BTreeMap<String, PendingFile>> {
    let recorded = |file: &RecordedFile| -> Vec<Option<RecordedVersion>> {
        let clone = |version: &Option<RecordedVersion>| {
            version.as_ref().map(|version| RecordedVersion {
                blob: version.blob.clone(),
                binary: version.binary,
            })
        };
        let mut versions = vec![clone(&file.accepted), clone(&file.left)];
        if let Some((from, to)) = &file.while_closed {
            versions.push(clone(from));
            versions.push(clone(to));
        }
        versions
    };
    let mut objects = Vec::new();
    for file in &record.files {
        for version in recorded(file).into_iter().flatten() {
            objects.push(version.blob);
        }
    }
    let mut contents = store.objects_contents(&objects)?.into_iter();
    let mut read = |version: &Option<RecordedVersion>| -> Result<Version> {
        let Some(version) = version else {
            return Ok(Version::Absent);
        };
        let bytes = contents.next().flatten();
        if version.binary {
            return Ok(Version::Binary(version.blob.clone()));
        }
        let bytes = bytes.with_context(|| format!("the blob {} is gone", version.blob))?;
        Ok(Version::from_bytes(bytes, || Some(version.blob.clone())))
    };
    let mut files = BTreeMap::new();
    for file in &record.files {
        let versions = recorded(file);
        // A path that would lead out of the work tree isn't one of its files.
        if !is_work_tree_path(&file.path) {
            log::warn!("ignoring the pending file {:?}: not a path in the work tree", file.path);
            // Past its contents.
            for version in &versions {
                read(version).ok();
            }
            continue;
        }
        let accepted = read(&versions[0])?;
        let left = read(&versions[1])?;
        let while_closed = if versions.len() == 4 {
            Some((read(&versions[2])?, read(&versions[3])?))
        } else {
            None
        };
        files.insert(
            file.path.clone(),
            PendingFile {
                accepted,
                left,
                first_turn: file.first_turn,
                since: file
                    .since
                    .map(|since| SystemTime::UNIX_EPOCH + Duration::from_millis(since)),
                while_closed,
            },
        );
    }
    Ok(files)
}

/// Whether `path` names a file inside a work tree: relative, `/`-separated,
/// without `.` or `..` parts, a drive or a root.
pub(crate) fn is_work_tree_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The pending changes restored after Solo was closed, with what changed on
/// disk meanwhile: in a terminal that kept running, that's its agent's, so
/// it's pending (not taken in as the user's) and marked as changed while
/// Solo was closed.
pub(crate) fn changed_while_closed(
    store: &SnapshotStore,
    files: BTreeMap<String, PendingFile>,
) -> BTreeMap<String, PendingFile> {
    files
        .into_iter()
        .map(|(path, mut file)| {
            let current = current_version(store, &store.abs_path(&path));
            if current != file.left {
                file.while_closed = Some((file.left.clone(), current.clone()));
                file.left = current;
            }
            (path, file)
        })
        .collect()
}
/// Rows `old` of one text became rows `new` of another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LineEdit {
    pub old: Range<u32>,
    pub new: Range<u32>,
}

impl LineEdit {
    fn old_len(&self) -> i64 {
        i64::from(self.old.end - self.old.start)
    }

    fn new_len(&self) -> i64 {
        i64::from(self.new.end - self.new.start)
    }
}

/// The line edits that turn `old` into `new`.
pub(crate) fn line_edits(old: &str, new: &str) -> Vec<LineEdit> {
    if old == new {
        return Vec::new();
    }
    language::line_diff(old, new)
        .into_iter()
        .map(|(old, new)| LineEdit { old, new })
        .collect()
}

/// Lines with their line breaks, as rows count them.
fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn rows<'a>(lines: &[&'a str], rows: &Range<u32>) -> Vec<&'a str> {
    let start = (rows.start as usize).min(lines.len());
    let end = (rows.end as usize).clamp(start, lines.len());
    lines[start..end].to_vec()
}

/// Text as a buffer holds it: without a byte order mark, with `\n` line
/// endings.
pub(crate) fn normalized_text(text: String) -> String {
    let mut text = match text.strip_prefix('\u{feff}') {
        Some(text) => text.to_string(),
        None => text,
    };
    language::LineEnding::normalize(&mut text);
    text
}

/// SOLO: `text` with `edits` (by offset in it, sorted, not overlapping).
pub(crate) fn apply_edits(text: &str, edits: &[(Range<usize>, String)]) -> String {
    let mut result = String::with_capacity(text.len());
    let mut copied = 0;
    for (range, new_text) in edits {
        let start = range.start.clamp(copied, text.len());
        let end = range.end.clamp(start, text.len());
        result.push_str(text.get(copied..start).unwrap_or_default());
        result.push_str(new_text);
        copied = end;
    }
    result.push_str(text.get(copied..).unwrap_or_default());
    result
}

/// SOLO: The lines of a text as it is on disk: each line's text and its
/// line break (`\r\n`, `\n`, a lone `\r`, or none at the end), so that
/// they're the rows of its [`normalized_text`].
fn raw_lines(text: &str) -> Vec<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut ix = 0;
    while ix < bytes.len() {
        let end = match bytes[ix] {
            b'\n' => ix + 1,
            b'\r' if bytes.get(ix + 1) == Some(&b'\n') => ix + 2,
            b'\r' => ix + 1,
            _ => {
                ix += 1;
                continue;
            }
        };
        lines.push((&text[start..ix], &text[ix..end]));
        start = end;
        ix = end;
    }
    if start < text.len() {
        lines.push((&text[start..], ""));
    }
    lines
}

/// SOLO: For each row of `new`, the row of `old` it's unchanged from.
fn unchanged_rows(old: &str, new: &str) -> Vec<Option<usize>> {
    let old_count = lines(old).len();
    let new_count = lines(new).len();
    let mut rows = vec![None; new_count];
    let end = LineEdit {
        old: old_count as u32..old_count as u32,
        new: new_count as u32..new_count as u32,
    };
    let (mut old_row, mut new_row) = (0, 0);
    for edit in line_edits(old, new).iter().chain([&end]) {
        while new_row < (edit.new.start as usize).min(new_count) && old_row < old_count {
            rows[new_row] = Some(old_row);
            old_row += 1;
            new_row += 1;
        }
        old_row = edit.old.end as usize;
        new_row = edit.new.end as usize;
    }
    rows
}

/// SOLO: What to write to a file rejecting changed, byte for byte. On disk
/// it's `disk`; its buffer had `before` and rejecting left `after` there,
/// putting back lines of `accepted` (all [`normalized_text`]). The lines it
/// didn't touch stay as they are on disk, with their line breaks and the
/// byte order mark; the lines it put back get the line breaks they have in
/// the accepted version as it was on disk, which is one of
/// `accepted_on_disk` when it's known (else those of the lines next to
/// them). When rejecting puts all of the accepted version back and its
/// bytes are known, it's those bytes. `accepted_on_disk` are newest last:
/// a newer one is the accepted version's own bytes rather than an older one
/// with the same text (but other line breaks). `None` if `disk` isn't
/// `before`.
pub(crate) fn rejected_bytes(
    disk: &[u8],
    before: &str,
    after: &str,
    accepted: &str,
    accepted_on_disk: &[Vec<u8>],
) -> Option<Vec<u8>> {
    let disk = std::str::from_utf8(disk).ok()?;
    let (bom, body) = match disk.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", disk),
    };
    if normalized_text(body.to_string()) != before {
        return None;
    }
    let references: Vec<(&str, String)> = accepted_on_disk
        .iter()
        .filter_map(|bytes| std::str::from_utf8(bytes).ok())
        .map(|text| (text, normalized_text(text.to_string())))
        .collect();
    if after == accepted
        && let Some((text, _)) = references
            .iter()
            .rev()
            .find(|(_, normalized)| normalized == accepted)
    {
        return Some(text.as_bytes().to_vec());
    }
    // The line breaks of the accepted version's rows, where known.
    let accepted_count = lines(accepted).len();
    let mut accepted_breaks: Vec<Option<&str>> = vec![None; accepted_count];
    for (text, normalized) in references.iter().rev() {
        let raw = raw_lines(text.strip_prefix('\u{feff}').unwrap_or(text));
        for (row, from) in unchanged_rows(normalized, accepted).into_iter().enumerate() {
            if accepted_breaks[row].is_none()
                && let Some((_, line_break)) = from.and_then(|from| raw.get(from))
            {
                accepted_breaks[row] = Some(line_break);
            }
        }
    }
    let disk_lines = raw_lines(body);
    let from_disk = unchanged_rows(before, after);
    let from_accepted = unchanged_rows(accepted, after);
    let after_lines = lines(after);
    // A put back line's break when the accepted version's isn't known: that
    // of the line before it on disk, else after it, else `\n`.
    let neighbor_break = |row: usize| -> &str {
        let disk_break = |row: usize| {
            from_disk[row]
                .and_then(|from| disk_lines.get(from))
                .map(|(_, line_break)| *line_break)
                .filter(|line_break| !line_break.is_empty())
        };
        (0..row)
            .rev()
            .find_map(disk_break)
            .or_else(|| (row + 1..after_lines.len()).find_map(disk_break))
            .unwrap_or("\n")
    };
    let mut out = String::with_capacity(disk.len());
    out.push_str(bom);
    for (row, line) in after_lines.iter().enumerate() {
        if let Some((text, line_break)) = from_disk[row].and_then(|from| disk_lines.get(from)) {
            out.push_str(text);
            out.push_str(line_break);
            continue;
        }
        match line.strip_suffix('\n') {
            Some(text) => {
                out.push_str(text);
                let line_break = from_accepted[row]
                    .and_then(|from| accepted_breaks.get(from).copied().flatten())
                    .filter(|line_break| !line_break.is_empty())
                    .unwrap_or_else(|| neighbor_break(row));
                out.push_str(line_break);
            }
            None => out.push_str(line),
        }
    }
    Some(out.into_bytes())
}

/// Whether two row ranges touch: they overlap, or an empty one (a point
/// where lines were removed or will be inserted) is at or inside the other.
pub(crate) fn touches(left: &Range<u32>, right: &Range<u32>) -> bool {
    if left.is_empty() || right.is_empty() {
        let (point, range) = if left.is_empty() {
            (left.start, right)
        } else {
            (right.start, left)
        };
        return range.start <= point && point <= range.end;
    }
    left.start < right.end && right.start < left.end
}

/// Where rows `range` of the old text are in the new one, through `edits`
/// (old → new). Edits that touch the range widen it to all they became.
fn map_forward(range: &Range<u32>, edits: &[LineEdit]) -> Range<u32> {
    let shift = |row: u32| -> u32 {
        let delta: i64 = edits
            .iter()
            .filter(|edit| edit.old.end <= row && !touches(&edit.old, range))
            .map(|edit| edit.new_len() - edit.old_len())
            .sum();
        (i64::from(row) + delta).max(0) as u32
    };
    let mut start = shift(range.start);
    let mut end = shift(range.end).max(start);
    for edit in edits.iter().filter(|edit| touches(&edit.old, range)) {
        start = start.min(edit.new.start);
        end = end.max(edit.new.end);
    }
    start..end
}

/// [`map_forward`] the other way: where rows of the new text were in the old.
fn map_backward(range: &Range<u32>, edits: &[LineEdit]) -> Range<u32> {
    let reversed: Vec<LineEdit> = edits
        .iter()
        .map(|edit| LineEdit {
            old: edit.new.clone(),
            new: edit.old.clone(),
        })
        .collect();
    map_forward(range, &reversed)
}

/// `accepted` with the edits someone else made from `left` to `current`
/// that don't touch the pending ones (`accepted` → `left`): they aren't for
/// the user to review (see the action log's `apply_non_conflicting_edits`).
pub(crate) fn apply_non_conflicting(accepted: &str, left: &str, current: &str) -> String {
    if left == current {
        return accepted.to_string();
    }
    if accepted == left {
        return current.to_string();
    }
    let pending = line_edits(accepted, left);
    let others = line_edits(left, current);
    let mut result: Vec<&str> = lines(accepted);
    let new_lines = lines(current);
    let mut pending_ix = 0;
    let mut other_ix = 0;
    let mut applied_delta = 0i64;
    let mut rebased_delta = 0i64;
    while other_ix < others.len() {
        let mut other = others[other_ix].clone();
        other_ix += 1;
        let mut conflict = false;
        // Past the pending edits before this one, or that it touches.
        while let Some(pending_edit) = pending.get(pending_ix) {
            if other.old.end < pending_edit.new.start
                || (!pending_edit.new.is_empty() && other.old.end == pending_edit.new.start)
            {
                break;
            } else if other.old.start > pending_edit.new.end
                || (!pending_edit.new.is_empty() && other.old.start == pending_edit.new.end)
            {
                rebased_delta += pending_edit.new_len() - pending_edit.old_len();
                pending_ix += 1;
            } else {
                conflict = true;
                if others.get(other_ix).is_some_and(|next| {
                    next.old.start < pending_edit.new.end && pending_edit.new.start < next.old.end
                }) {
                    other = others[other_ix].clone();
                    other_ix += 1;
                } else {
                    rebased_delta += pending_edit.new_len() - pending_edit.old_len();
                    pending_ix += 1;
                }
            }
        }
        if !conflict {
            let start = (i64::from(other.old.start) + applied_delta - rebased_delta).max(0) as usize;
            let end = (i64::from(other.old.end) + applied_delta - rebased_delta).max(0) as usize;
            let start = start.min(result.len());
            let end = end.clamp(start, result.len());
            result.splice(start..end, rows(&new_lines, &other.new));
            applied_delta += other.new_len() - other.old_len();
        }
    }
    result.concat()
}

/// `accepted` with the pending edits (`accepted` → `current`) that the user
/// committed as they are in `committed` (see the action log's
/// `keep_committed_edits`).
pub(crate) fn keep_committed(accepted: &str, current: &str, committed: &str) -> String {
    if current == committed {
        return committed.to_string();
    }
    let pending = line_edits(accepted, current);
    let committed_edits = line_edits(accepted, committed);
    let current_lines = lines(current);
    let committed_lines = lines(committed);
    let mut result: Vec<&str> = lines(accepted);
    let mut row_delta = 0i64;
    let mut pending = pending.into_iter().peekable();
    for committed_edit in committed_edits {
        while let Some(edit) = pending.peek() {
            if committed_edit.old == edit.old {
                if rows(&current_lines, &edit.new) == rows(&committed_lines, &committed_edit.new) {
                    let start = (i64::from(edit.old.start) + row_delta).max(0) as usize;
                    let end = (i64::from(edit.old.end) + row_delta).max(0) as usize;
                    let start = start.min(result.len());
                    let end = end.clamp(start, result.len());
                    result.splice(start..end, rows(&current_lines, &edit.new));
                    row_delta += edit.new_len() - edit.old_len();
                }
            } else if edit.old.start >= committed_edit.old.end {
                break;
            }
            pending.next();
        }
    }
    result.concat()
}

/// `accepted` with the pending edits (`accepted` → `current`) taken in,
/// except those `stays_pending` keeps.
pub(crate) fn accept_edits(
    accepted: &str,
    current: &str,
    stays_pending: impl Fn(&LineEdit) -> bool,
) -> String {
    let edits = line_edits(accepted, current);
    if edits.iter().all(|edit| !stays_pending(edit)) {
        return current.to_string();
    }
    let accepted_lines = lines(accepted);
    let current_lines = lines(current);
    let mut result = Vec::new();
    let mut row = 0u32;
    for edit in &edits {
        result.extend(rows(&accepted_lines, &(row..edit.old.start)));
        if stays_pending(edit) {
            result.extend(rows(&accepted_lines, &edit.old));
        } else {
            result.extend(rows(&current_lines, &edit.new));
        }
        row = edit.old.end;
    }
    result.extend(rows(&accepted_lines, &(row..accepted_lines.len() as u32)));
    result.concat()
}

/// The rows of `current` that a turn's edits (`before` → `after`) are at now.
fn turn_rows_now(before: &str, after: &str, current: &str) -> Vec<Range<u32>> {
    let since = line_edits(after, current);
    line_edits(before, after)
        .iter()
        .map(|edit| map_forward(&edit.new, &since))
        .collect()
}

/// What's accepted when a turn ends (or later, if the review was open then):
/// the pending edits of earlier turns, which had until now to be reviewed.
/// Those that touch the turn's own edits (`before` → `after`) stay pending;
/// a file the turn didn't change (`None`) has none left.
pub(crate) fn auto_keep(accepted: &str, current: &str, turn: Option<(&str, &str)>) -> String {
    let Some((before, after)) = turn else {
        return current.to_string();
    };
    let turn_rows = turn_rows_now(before, after, current);
    accept_edits(accepted, current, |edit| {
        turn_rows.iter().any(|rows| touches(&edit.new, rows))
    })
}

/// A turn's versions of a file: before it and when it ended.
pub(crate) struct TurnVersions<'a> {
    pub number: usize,
    pub before: &'a str,
    pub after: &'a str,
}

/// Which turns each pending edit (`accepted` → `current`) comes from, like
/// `git blame`: the edit is followed back through the turns, newest first,
/// and a turn whose own edits it touches is one. The rows are `current`'s.
pub(crate) fn edit_turns(
    accepted: &str,
    current: &str,
    turns_newest_first: &[TurnVersions],
) -> Vec<(Range<u32>, BTreeSet<usize>)> {
    let edits = line_edits(accepted, current);
    if edits.is_empty() {
        return Vec::new();
    }
    // For each turn, how its end became the next version, and its edits.
    let mut steps = Vec::with_capacity(turns_newest_first.len());
    let mut later = current;
    for turn in turns_newest_first {
        steps.push((
            turn.number,
            line_edits(turn.after, later),
            line_edits(turn.before, turn.after),
        ));
        later = turn.before;
    }
    edits
        .into_iter()
        .map(|edit| {
            let mut range = edit.new.clone();
            let mut turns = BTreeSet::new();
            for (number, since, own) in &steps {
                range = map_backward(&range, since);
                if own.iter().any(|own| touches(&own.new, &range)) {
                    turns.insert(*number);
                }
                range = map_backward(&range, own);
            }
            (edit.new, turns)
        })
        .collect()
}

/// The turns of the edits that touch rows `rows` of the current text.
pub(crate) fn turns_at(
    edit_turns: &[(Range<u32>, BTreeSet<usize>)],
    rows: &Range<u32>,
) -> BTreeSet<usize> {
    edit_turns
        .iter()
        .filter(|(edit_rows, _)| touches(edit_rows, rows))
        .flat_map(|(_, turns)| turns.iter().copied())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_touches() {
        assert!(touches(&(1..3), &(2..4)));
        assert!(!touches(&(1..3), &(3..4)));
        // A removal at row 3 touches the lines on both sides.
        assert!(touches(&(3..3), &(1..3)));
        assert!(touches(&(3..3), &(3..5)));
        assert!(!touches(&(3..3), &(4..5)));
    }

    #[test]
    fn test_apply_non_conflicting() {
        let accepted = "a\nb\nc\nd\ne\nf\n";
        // The agent changed b.
        let left = "a\nB\nc\nd\ne\nf\n";
        // Then the user changed e, and added a line at the end.
        let current = "a\nB\nc\nd\nE\nf\ng\n";
        assert_eq!(
            apply_non_conflicting(accepted, left, current),
            "a\nb\nc\nd\nE\nf\ng\n"
        );
        // An edit of the user's on the agent's line stays pending.
        let current = "a\nB2\nc\nd\ne\nf\n";
        assert_eq!(apply_non_conflicting(accepted, left, current), accepted);
        // Nothing pending: everything the user did is accepted.
        assert_eq!(
            apply_non_conflicting(accepted, accepted, current),
            current
        );
        // With lines added before the agent's edit.
        let left = "a\nb\nc\nd\nE\nf\n";
        let current = "x\ny\na\nb\nc\nd\nE\nf\n";
        assert_eq!(
            apply_non_conflicting(accepted, left, current),
            "x\ny\na\nb\nc\nd\ne\nf\n"
        );
    }

    #[test]
    fn test_keep_committed() {
        let accepted = "a\nb\nc\nd\ne\n";
        let current = "a\nB\nc\nd\nE\n";
        // The user committed the change to b, not the one to e.
        let committed = "a\nB\nc\nd\ne\n";
        assert_eq!(
            keep_committed(accepted, current, committed),
            "a\nB\nc\nd\ne\n"
        );
        // Committed as it is.
        assert_eq!(keep_committed(accepted, current, current), current);
        // Committed something else: nothing is accepted.
        assert_eq!(
            keep_committed(accepted, current, "a\nX\nc\nd\ne\n"),
            accepted
        );
    }

    #[test]
    fn test_auto_keep_keeps_what_the_turn_touched() {
        let accepted = "a\nb\nc\nd\ne\nf\ng\nh\n";
        // The first turn changed b, the second g.
        let first = "a\nB\nc\nd\ne\nf\ng\nh\n";
        let second = "a\nB\nc\nd\ne\nf\nG\nh\n";
        // At the second's end, b is accepted; g stays pending.
        assert_eq!(
            auto_keep(accepted, second, Some((first, second))),
            "a\nB\nc\nd\ne\nf\ng\nh\n"
        );
        // A turn that changed the line again keeps it pending.
        let again = "a\nB2\nc\nd\ne\nf\ng\nh\n";
        assert_eq!(auto_keep(accepted, again, Some((first, again))), accepted);
        // A turn that didn't change the file: all of it is accepted.
        assert_eq!(auto_keep(accepted, second, None), second);
    }

    #[test]
    fn test_edit_turns() {
        let accepted = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let first = "a\nB\nc\nd\ne\nf\ng\nh\n";
        // The user adds a line at the top between the turns.
        let between = "top\na\nB\nc\nd\ne\nf\ng\nh\n";
        let second = "top\na\nB\nc\nd\ne\nf\nG\nh\n";
        let current = second;
        let turns = [
            TurnVersions {
                number: 2,
                before: between,
                after: second,
            },
            TurnVersions {
                number: 1,
                before: accepted,
                after: first,
            },
        ];
        let blamed = edit_turns(accepted, current, &turns);
        let by_rows: Vec<(Range<u32>, Vec<usize>)> = blamed
            .iter()
            .map(|(rows, turns)| (rows.clone(), turns.iter().copied().collect()))
            .collect();
        assert_eq!(
            by_rows,
            vec![(0..1, vec![]), (2..3, vec![1]), (7..8, vec![2])]
        );
        assert_eq!(
            turns_at(&blamed, &(7..8)).into_iter().collect::<Vec<_>>(),
            vec![2]
        );
        // Changed by both turns.
        let second = "a\nB2\nc\nd\ne\nf\ng\nh\n";
        let turns = [
            TurnVersions {
                number: 2,
                before: first,
                after: second,
            },
            TurnVersions {
                number: 1,
                before: accepted,
                after: first,
            },
        ];
        let blamed = edit_turns(accepted, second, &turns);
        assert_eq!(blamed.len(), 1);
        assert_eq!(blamed[0].1.iter().copied().collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn test_accept_edits() {
        let accepted = "a\nb\nc\n";
        let current = "A\nb\nC\n";
        assert_eq!(
            accept_edits(accepted, current, |edit| edit.old.start == 0),
            "a\nb\nC\n"
        );
        assert_eq!(accept_edits(accepted, current, |_| false), current);
        assert_eq!(accept_edits(accepted, current, |_| true), accepted);
    }

    #[test]
    fn test_keep_review_changes() {
        let file = |accepted: &str, left: &str| PendingFile {
            accepted: Version::Text(accepted.into()),
            left: Version::Text(left.into()),
            first_turn: 1,
            since: None,
            while_closed: None,
        };
        let input = BTreeMap::from_iter([
            ("kept.txt".to_string(), file("a", "b")),
            ("edited.txt".to_string(), file("a", "b")),
            ("changed.txt".to_string(), file("a", "b")),
            ("same.txt".to_string(), file("a", "b")),
        ]);
        // Meanwhile the review kept one file and changed another.
        let mut current = input.clone();
        current.remove("kept.txt");
        current.insert("edited.txt".to_string(), file("a", "c"));
        current.insert("changed.txt".to_string(), file("a", "c"));
        // The turn's end, from the input: it changed changed.txt.
        let ended = BTreeMap::from_iter([
            ("kept.txt".to_string(), file("a", "b")),
            ("edited.txt".to_string(), file("a", "b")),
            ("changed.txt".to_string(), file("a", "d")),
            ("same.txt".to_string(), file("a", "e")),
        ]);
        let result = keep_review_changes(&input, &current, &["changed.txt".to_string()], ended);
        assert!(!result.contains_key("kept.txt"));
        assert_eq!(result["edited.txt"], file("a", "c"));
        assert_eq!(result["changed.txt"], file("a", "d"));
        assert_eq!(result["same.txt"], file("a", "e"));
    }

    #[test]
    fn test_is_work_tree_path() {
        assert!(is_work_tree_path("src/a.cpp"));
        assert!(is_work_tree_path("a"));
        for bad in ["", "../a", "src/../../a", "/etc/a", "C:/a", "src\\a", "./a", "a//b"] {
            assert!(!is_work_tree_path(bad), "{bad}");
        }
    }

    #[test]
    fn test_normalized_text() {
        assert_eq!(normalized_text("\u{feff}a\r\nb\r\n".into()), "a\nb\n");
    }

    #[test]
    fn test_apply_edits() {
        assert_eq!(
            apply_edits(
                "one\ntwo\nthree\n",
                &[(0..0, "zero\n".into()), (4..8, String::new())]
            ),
            "zero\none\nthree\n"
        );
    }

    #[test]
    fn test_raw_lines() {
        assert_eq!(
            raw_lines("a\r\nb\nc\rd"),
            vec![("a", "\r\n"), ("b", "\n"), ("c", "\r"), ("d", "")]
        );
        assert_eq!(
            raw_lines("project.\n\r\n"),
            vec![("project.", "\n"), ("", "\r\n")]
        );
    }

    /// SOLO: Rejecting writes the lines it didn't touch as they are on
    /// disk, and the lines it puts back as they are in the accepted version
    /// (G59).
    #[test]
    fn test_rejected_bytes() {
        let normalized = |text: &str| normalized_text(text.to_string());
        let reject = |disk: &str, after: &str, accepted_on_disk: &str| {
            let references = if accepted_on_disk.is_empty() {
                Vec::new()
            } else {
                vec![accepted_on_disk.as_bytes().to_vec()]
            };
            let accepted = normalized(if accepted_on_disk.is_empty() {
                after
            } else {
                accepted_on_disk
            });
            rejected_bytes(
                disk.as_bytes(),
                &normalized(disk),
                after,
                &accepted,
                &references,
            )
            .map(|bytes| String::from_utf8(bytes).unwrap())
        };

        // LF.
        assert_eq!(
            reject("a\nb\nADDED\nc\n", "a\nb\nc\n", "").as_deref(),
            Some("a\nb\nc\n")
        );
        // CRLF stays CRLF, also for a line put back without its version on
        // disk.
        assert_eq!(
            reject("a\r\nb\r\nADDED\r\nc\r\n", "a\nb\nc\n", "").as_deref(),
            Some("a\r\nb\r\nc\r\n")
        );
        assert_eq!(
            reject("a\r\nc\r\n", "a\nb\nc\n", "").as_deref(),
            Some("a\r\nb\r\nc\r\n")
        );
        // CRLF with a BOM.
        assert_eq!(
            reject(
                "\u{feff}a\r\nX\r\nc\r\n",
                "a\nb\nc\n",
                "\u{feff}a\r\nb\r\nc\r\n"
            )
            .as_deref(),
            Some("\u{feff}a\r\nb\r\nc\r\n")
        );
        // Mixed: everything rejected is the accepted bytes.
        let accepted = "# Title\r\nThis is the project.\n\r\n";
        assert_eq!(
            reject(
                "# Title\r\nThis is the project.\nAgent line\r\n\r\n",
                "# Title\nThis is the project.\n\n",
                accepted
            )
            .as_deref(),
            Some(accepted)
        );
        // Mixed, one hunk of two rejected: the other stays as on disk, the
        // line put back has its own line break.
        assert_eq!(
            reject(
                "one\r\nTWO\r\nthree\r\nNEW\n",
                "one\ntwo\nthree\nNEW\n",
                "one\r\ntwo\nthree\r\n"
            )
            .as_deref(),
            Some("one\r\ntwo\nthree\r\nNEW\n")
        );
        // Without a line break at the end.
        assert_eq!(
            reject("a\r\nb\r\nc", "a\nb", "a\r\nb").as_deref(),
            Some("a\r\nb")
        );
        // A turn that only changed CRLF to LF, accepted, and then one that
        // added a line: rejecting it gives back the LF the user accepted,
        // not the CRLF from before.
        let crlf = "a\r\nb\r\n".as_bytes().to_vec();
        let lf = "a\nb\n".as_bytes().to_vec();
        assert_eq!(
            rejected_bytes(
                b"a\nb\nadded\n",
                "a\nb\nadded\n",
                "a\nb\n",
                "a\nb\n",
                &[crlf, lf]
            )
            .map(|bytes| String::from_utf8(bytes).unwrap())
            .as_deref(),
            Some("a\nb\n")
        );
        // The disk isn't what the buffer had: nothing.
        assert_eq!(rejected_bytes(b"other\n", "a\n", "", "", &[]), None);
    }
}
