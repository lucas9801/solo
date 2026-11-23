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

#[derive(Serialize, Deserialize)]
struct Note {
    path: PathBuf,
    state: String,
    #[serde(default)]
    ingested: bool,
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

/// Removes the notes of files that were read and are no longer `pending`: a
/// later edit keeps them again. Notes of files that couldn't be kept stay.
pub(crate) fn forget_resolved(directory: &Path, pending: impl Fn(&Path) -> bool) {
    for original in read(directory) {
        if !original.ingested || original.kept == Kept::Skipped || pending(&original.path) {
            continue;
        }
        let note = directory.join(format!("{}.json", original.name));
        if let Err(error) = std::fs::remove_file(&note)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("failed to remove {note:?}: {error}");
        }
    }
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
