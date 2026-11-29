//! SOLO: The files an agent was about to edit, as the agent hook kept them
//! (`solo-agent-hook record`) in a terminal's folder under the snapshot
//! storage, for folders too big to snapshot: each file's original is what it
//! was before the agent first edited it since the review last accepted it.
//!
//! The hook writes `<name>.json` (a note: the file's path, what became of it,
//! and whether Solo has read it) and, for a file that was there, its copy
//! `<name>.orig`. When a turn ends, Solo reads the copies into the snapshot
//! store (`ingest`) and keeps the notes, so a later edit of the file doesn't
//! keep the edited file as its original; the notes of files that are no
//! longer pending go (`forget_resolved`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Notes and copies of terminals nobody used for this long are removed.
const MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// Where the terminal `key`'s originals are kept: the folder Solo gives the
/// agent hook (`SOLO_AGENT_ORIGINALS`).
pub(crate) fn directory(storage_root: &Path, key: &str) -> PathBuf {
    storage_root.join("originals").join(key)
}

/// The file in a terminal's folder whose presence tells the hook to keep
/// files; it lists, as JSON, the folders the hook keeps files in (see
/// [`enable`]).
const ENABLED_FILE: &str = "enabled";

#[derive(Default, Serialize, Deserialize)]
struct Enabled {
    /// The folders the hook keeps files in.
    roots: Vec<PathBuf>,
    /// Folders below those that are snapshotted as a whole (nested
    /// repositories, say): nothing is kept in them.
    #[serde(default)]
    excluded: Vec<PathBuf>,
}

/// The switch, `None` if there is none. Any other failure to read it (it's
/// locked, say) is an error: it says nothing about whether it's on.
fn read_enabled(directory: &Path) -> std::io::Result<Option<Enabled>> {
    match std::fs::read(directory.join(ENABLED_FILE)) {
        Ok(contents) => Ok(Some(serde_json::from_slice(&contents).unwrap_or_default())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Writes the switch in one piece: the hook reads it at any time.
fn write_enabled(directory: &Path, enabled: &Enabled) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let contents = serde_json::to_vec(enabled).map_err(std::io::Error::other)?;
    let temporary = directory.join(format!("{ENABLED_FILE}.tmp"));
    std::fs::write(&temporary, contents)?;
    std::fs::rename(&temporary, directory.join(ENABLED_FILE))
}

/// The parts of a path, for comparing paths: without letter case on Windows,
/// where `/` and `\` and the `\\?\` prefix don't tell paths apart either.
fn path_parts(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy();
    let parts: Vec<String> = if !cfg!(windows) {
        text.split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        let mut text = text.replace('/', "\\").to_lowercase();
        if let Some(unc) = text.strip_prefix("\\\\?\\unc\\") {
            text = format!("\\\\{unc}");
        } else if let Some(plain) = text.strip_prefix("\\\\?\\") {
            text = plain.to_string();
        }
        text.split('\\')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    };
    // `.` and `..` are resolved by their text, not the disk's links.
    let mut resolved: Vec<String> = Vec::new();
    for part in parts {
        match part.as_str() {
            "." => {}
            ".." => {
                resolved.pop();
            }
            _ => resolved.push(part),
        }
    }
    resolved
}

fn same_path(left: &Path, right: &Path) -> bool {
    path_parts(left) == path_parts(right)
}

/// Whether `path` is `root` or below it.
pub(crate) fn is_under(path: &Path, root: &Path) -> bool {
    let (path, root) = (path_parts(path), path_parts(root));
    path.len() >= root.len() && path[..root.len()] == root[..]
}

#[derive(Serialize, Deserialize)]
struct Note {
    path: PathBuf,
    state: String,
    #[serde(default)]
    ingested: bool,
    /// When the hook kept the file, in milliseconds since the epoch.
    #[serde(default)]
    at_ms: u64,
}

/// What became of a file the agent was about to edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    /// Its copy.
    File(PathBuf),
    /// It wasn't there.
    Absent,
    /// It couldn't be kept (too big, say).
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Original {
    name: String,
    /// The file's absolute path.
    pub path: PathBuf,
    pub kept: Kept,
    pub ingested: bool,
    pub at_ms: u64,
}

/// SOLO: How long a note without its copy is waited for.
const STUCK_NOTE_MS: u64 = 10 * 60 * 1000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The notes in `directory` that are complete: with their copy, if they have
/// one.
pub(crate) fn read(directory: &Path) -> Vec<Original> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut originals = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Some(name) = path
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        // Being written, maybe: read again later.
        let Ok(note) = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|contents| Ok(serde_json::from_slice::<Note>(&contents)?))
        else {
            continue;
        };
        let copy = directory.join(format!("{name}.orig"));
        let kept = match note.state.as_str() {
            "file" if copy.exists() => Kept::File(copy),
            // Its copy is in the store by then.
            "file" if note.ingested => Kept::File(copy),
            // Its copy never came (the hook was killed): not worth waiting
            // for once it's been a while.
            "file" => {
                if note.at_ms + STUCK_NOTE_MS < now_ms() {
                    std::fs::remove_file(&path).ok();
                }
                continue;
            }
            "absent" => Kept::Absent,
            _ => Kept::Skipped,
        };
        originals.push(Original {
            name,
            path: note.path,
            kept,
            ingested: note.ingested,
            at_ms: note.at_ms,
        });
    }
    originals.sort_by(|left, right| left.path.cmp(&right.path));
    originals
}

/// Notes that Solo has read `originals`, and drops their copies (the store
/// has them).
pub(crate) fn mark_ingested(directory: &Path, originals: &[&Original]) {
    for original in originals {
        let note = Note {
            path: original.path.clone(),
            state: match original.kept {
                Kept::File(_) => "file",
                Kept::Absent => "absent",
                Kept::Skipped => "skipped",
            }
            .to_string(),
            ingested: true,
            at_ms: original.at_ms,
        };
        let path = directory.join(format!("{}.json", original.name));
        let temporary = directory.join(format!("{}.json.tmp", original.name));
        let written = serde_json::to_vec(&note)
            .map_err(anyhow::Error::from)
            .and_then(|contents| Ok(std::fs::write(&temporary, contents)?))
            .and_then(|()| Ok(std::fs::rename(&temporary, &path)?));
        if let Err(error) = written {
            log::warn!(
                "failed to note that {:?} was read: {error:#}",
                original.path
            );
            continue;
        }
        if let Kept::File(copy) = &original.kept
            && let Err(error) = std::fs::remove_file(copy)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("failed to remove {copy:?}: {error}");
        }
    }
}

/// Removes the notes of files in the work tree (those `relative` makes a
/// path of) that were read and are no longer `pending`: a later edit keeps
/// them again. A note of a file that couldn't be kept goes when the file
/// isn't `unrecorded` (listed by name) anymore. Notes of files elsewhere
/// (another folder of the terminal) are left alone.
pub(crate) fn forget_resolved(
    directory: &Path,
    relative: impl Fn(&Path) -> Option<String>,
    pending: impl Fn(&str) -> bool,
    unrecorded: impl Fn(&str) -> bool,
) {
    for original in read(directory) {
        let Some(relative) = relative(&original.path) else {
            continue;
        };
        let wanted = if original.kept == Kept::Skipped {
            unrecorded(&relative)
        } else {
            pending(&relative)
        };
        if !original.ingested || wanted {
            continue;
        }
        remove_note(directory, &original);
    }
}

fn remove_note(directory: &Path, original: &Original) {
    let note = directory.join(format!("{}.json", original.name));
    if let Err(error) = std::fs::remove_file(&note)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("failed to remove {note:?}: {error}");
    }
    if let Kept::File(copy) = &original.kept {
        std::fs::remove_file(copy).ok();
    }
}

/// Removes the notes the hook made, between `from_ms` and `to_ms`
/// (milliseconds since the epoch), that Solo hasn't read, of files `inside` a
/// folder that's snapshotted as a whole: the hook keeps files in folders
/// inside one that's recorded file by file, but nothing reads these, and a
/// later read would take them for the accepted versions. Notes of other
/// turns are left for their own.
pub(crate) fn forget_unread_in(
    directory: &Path,
    from_ms: u64,
    to_ms: u64,
    inside: impl Fn(&Path) -> bool,
) {
    for original in read(directory) {
        if !original.ingested
            && (from_ms..=to_ms).contains(&original.at_ms)
            && inside(&original.path)
        {
            remove_note(directory, &original);
        }
    }
}

/// Removes the notes Solo hasn't read that the hook made before `before_ms`:
/// they're from before this run of Solo, from turns that never ended or
/// ended unseen. Later ones are the turn that's starting.
pub(crate) fn forget_unread_before(directory: &Path, before_ms: u64) {
    for original in read(directory) {
        if !original.ingested && original.at_ms < before_ms {
            remove_note(directory, &original);
        }
    }
}

/// Turns the hook on for the files in `root` (a folder recorded file by
/// file). What was kept before isn't touched: a turn only takes what the hook
/// made during it (see [`read_between`]).
pub(crate) fn enable(directory: &Path, root: &Path) {
    let enabled = match read_enabled(directory) {
        Ok(enabled) => enabled,
        Err(error) => {
            // Can't tell: leave it as it is.
            log::warn!("failed to read the switch in {directory:?}: {error}");
            return;
        }
    };
    let mut enabled = enabled.unwrap_or_default();
    let listed = enabled.roots.iter().any(|known| same_path(known, root));
    // Folders below it that were snapshotted as a whole are part of what it
    // records now.
    let was_excluded = enabled.excluded.iter().any(|known| is_under(known, root));
    if listed && !was_excluded {
        return;
    }
    enabled.excluded.retain(|known| !is_under(known, root));
    if !listed {
        enabled.roots.push(root.to_path_buf());
    }
    if let Err(error) = write_enabled(directory, &enabled) {
        log::warn!("failed to turn on keeping originals in {directory:?}: {error}");
    }
}

/// Turns the hook off for the files in `root` (it's snapshotted as a whole,
/// or can't be recorded). With no folder left, the switch goes. What the hook
/// kept stays: the turn before may not have read it yet.
pub(crate) fn disable(directory: &Path, root: &Path) {
    let mut enabled = match read_enabled(directory) {
        Ok(Some(enabled)) => enabled,
        Ok(None) => return,
        Err(error) => {
            log::warn!("failed to read the switch in {directory:?}: {error}");
            return;
        }
    };
    let before = enabled.roots.len();
    enabled.roots.retain(|known| !same_path(known, root));
    if enabled.roots.is_empty() {
        let switch = directory.join(ENABLED_FILE);
        match std::fs::remove_file(&switch) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // Still there (the hook has it open, say): tried again next time.
            Err(error) => {
                log::warn!("failed to turn off keeping originals in {directory:?}: {error}")
            }
        }
        return;
    }
    if enabled.roots.len() != before
        && let Err(error) = write_enabled(directory, &enabled)
    {
        log::warn!("failed to update {directory:?}: {error}");
    }
}

/// Tells the hook to keep nothing in `path`, a folder snapshotted as a whole
/// that's below one it keeps files in.
pub(crate) fn exclude(directory: &Path, path: &Path) {
    let Ok(Some(mut enabled)) = read_enabled(directory) else {
        return;
    };
    let below_a_root = enabled
        .roots
        .iter()
        .any(|root| is_under(path, root) && !same_path(path, root));
    if !below_a_root || enabled.excluded.iter().any(|known| same_path(known, path)) {
        return;
    }
    enabled.excluded.push(path.to_path_buf());
    if let Err(error) = write_enabled(directory, &enabled) {
        log::warn!("failed to update {directory:?}: {error}");
    }
}

/// The folders the hook keeps files in.
#[cfg(test)]
pub(crate) fn enabled_roots(directory: &Path) -> Vec<PathBuf> {
    read_enabled(directory)
        .ok()
        .flatten()
        .map(|enabled| enabled.roots)
        .unwrap_or_default()
}

/// The folders the hook keeps nothing in, below those.
#[cfg(test)]
pub(crate) fn excluded_folders(directory: &Path) -> Vec<PathBuf> {
    read_enabled(directory)
        .ok()
        .flatten()
        .map(|enabled| enabled.excluded)
        .unwrap_or_default()
}

/// The notes in `directory` that count as originals for a turn that started
/// at `started_ms` and ended at `ended_ms` (milliseconds since the epoch):
/// those Solo read, and those the hook made during the turn. Later ones are
/// the next turn's, whose edits may have started while this one's end was
/// still being recorded; they stay. An unread note from before the turn, of
/// a file `inside` the folder the turn is in, is from a turn that never ended
/// or from a time the folder was snapshotted as a whole: it's not what the
/// user accepted of anything, so it's removed, and a later edit keeps the
/// file again.
pub(crate) fn read_between(
    directory: &Path,
    started_ms: u64,
    ended_ms: u64,
    inside: impl Fn(&Path) -> bool,
) -> Vec<Original> {
    // Whether the switch is on doesn't matter: a later turn's folder being
    // snapshotted as a whole turns it off, and this turn's notes are still
    // there to read.
    let mut recent = Vec::new();
    for original in read(directory) {
        if original.ingested || original.at_ms >= started_ms && original.at_ms <= ended_ms {
            recent.push(original);
        } else if original.at_ms < started_ms && inside(&original.path) {
            remove_note(directory, &original);
        }
    }
    recent
}

/// Removes everything kept for a terminal.
pub(crate) fn remove_all(directory: &Path) {
    if let Err(error) = std::fs::remove_dir_all(directory)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("failed to remove {directory:?}: {error}");
    }
}

/// Removes the folders of terminals nobody used for [`MAX_AGE`].
pub(crate) fn remove_stale(storage_root: &Path) {
    let Ok(entries) = std::fs::read_dir(storage_root.join("originals")) else {
        return;
    };
    for entry in entries.flatten() {
        // The hook's log is a file here too.
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > MAX_AGE);
        if stale {
            remove_all(&entry.path());
        }
    }
}
