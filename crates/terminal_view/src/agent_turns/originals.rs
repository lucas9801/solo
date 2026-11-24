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
    roots: Vec<PathBuf>,
}

fn read_enabled(directory: &Path) -> Option<Enabled> {
    let contents = std::fs::read(directory.join(ENABLED_FILE)).ok()?;
    Some(serde_json::from_slice(&contents).unwrap_or_default())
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
        let Some(name) = path.file_stem().map(|name| name.to_string_lossy().into_owned()) else {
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
            "file" => continue,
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
            log::warn!("failed to note that {:?} was read: {error:#}", original.path);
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

/// Removes the notes the hook made that Solo hasn't read, of files in a
/// folder that's snapshotted as a whole: the hook keeps files in folders
/// inside one that's recorded file by file, but nothing reads these, and a
/// later read would take them for the accepted versions.
pub(crate) fn forget_unread_in(directory: &Path, inside: impl Fn(&Path) -> bool) {
    for original in read(directory) {
        if !original.ingested && inside(&original.path) {
            remove_note(directory, &original);
        }
    }
}

/// Turns the hook on for the files in `root` (a folder recorded file by
/// file). If it wasn't on for any, what was kept before goes.
pub(crate) fn enable(directory: &Path, root: &Path) {
    let mut enabled = read_enabled(directory);
    if enabled.as_ref().is_some_and(|enabled| enabled.roots.iter().any(|known| known == root)) {
        return;
    }
    if enabled.is_none() {
        remove_all(directory);
    }
    let roots = &mut enabled.get_or_insert_default().roots;
    roots.push(root.to_path_buf());
    let written = std::fs::create_dir_all(directory).and_then(|()| {
        std::fs::write(
            directory.join(ENABLED_FILE),
            serde_json::to_vec(&Enabled {
                roots: std::mem::take(roots),
            })
            .map_err(std::io::Error::other)?,
        )
    });
    if let Err(error) = written {
        log::warn!("failed to turn on keeping originals in {directory:?}: {error}");
    }
}

/// Turns the hook off for the files in `root` (it's snapshotted as a whole,
/// or can't be recorded): what it kept of them and Solo hasn't read goes.
/// With no folder left, everything goes, the switch first.
pub(crate) fn disable(directory: &Path, root: &Path) {
    let Some(mut enabled) = read_enabled(directory) else {
        return;
    };
    let before = enabled.roots.len();
    enabled.roots.retain(|known| known != root);
    if enabled.roots.is_empty() {
        let switch = directory.join(ENABLED_FILE);
        match std::fs::remove_file(&switch) {
            Ok(()) => remove_all(directory),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => remove_all(directory),
            // Still there (the hook has it open, say): the rest stays until
            // the next time, so notes don't outlive what they were kept for.
            Err(error) => log::warn!("failed to turn off keeping originals in {directory:?}: {error}"),
        }
        return;
    }
    if enabled.roots.len() != before {
        let written = serde_json::to_vec(&enabled)
            .map_err(std::io::Error::other)
            .and_then(|contents| std::fs::write(directory.join(ENABLED_FILE), contents));
        if let Err(error) = written {
            log::warn!("failed to update {directory:?}: {error}");
        }
        forget_unread_in(directory, |path| path.starts_with(root));
    }
}

/// Whether the hook is on for the terminal's folder at all.
pub(crate) fn is_enabled(directory: &Path) -> bool {
    directory.join(ENABLED_FILE).exists()
}

/// The folders the hook keeps files in.
#[cfg(test)]
pub(crate) fn enabled_roots(directory: &Path) -> Vec<PathBuf> {
    read_enabled(directory).map(|enabled| enabled.roots).unwrap_or_default()
}

/// The notes in `directory` that count as originals for a turn that started
/// at `started_ms` (milliseconds since the epoch, with some slack): those
/// Solo read, and those the hook made since. An unread note from before (of
/// a file `inside` the folder the turn is in; others aren't this turn's) is
/// from a turn that never ended, or from a folder snapshotted as a whole:
/// it's not what the user accepted of anything, so it's removed, and a later
/// edit keeps the file again. Without the switch, none.
pub(crate) fn read_since(
    directory: &Path,
    started_ms: u64,
    inside: impl Fn(&Path) -> bool,
) -> Vec<Original> {
    if !is_enabled(directory) {
        return Vec::new();
    }
    let (recent, stale): (Vec<Original>, Vec<Original>) =
        read(directory).into_iter().partition(|original| {
            original.ingested || original.at_ms >= started_ms || !inside(&original.path)
        });
    for original in &stale {
        remove_note(directory, original);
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
