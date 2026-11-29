//! SOLO: `solo-agent-hook record`, run as Claude Code runs it: the event on
//! stdin, the terminal's originals folder in `SOLO_AGENT_ORIGINALS`.

#![allow(
    clippy::disallowed_methods,
    reason = "runs the hook program synchronously, in tests"
)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

fn run_record(originals: &Path, file: &Path) -> std::process::ExitStatus {
    let event = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": file },
    })
    .to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_solo-agent-hook"))
        .arg("record")
        .env("SOLO_AGENT_ORIGINALS", originals)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(event.as_bytes())
        .unwrap();
    child.wait().unwrap()
}

fn file_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// A folder Solo snapshots as a whole has no switch: nothing is copied, so
/// no edit pays for a copy and no old original is left to be taken for the
/// accepted version later.
#[test]
fn nothing_is_kept_without_the_switch() {
    let temp = tempfile::tempdir().unwrap();
    let originals = temp.path().join("originals");
    std::fs::create_dir_all(&originals).unwrap();
    let file = temp.path().join("a.txt");
    std::fs::write(&file, "before").unwrap();
    assert!(run_record(&originals, &file).success());
    assert!(file_names(&originals).is_empty());

    // Only files in the folders the switch lists are kept.
    let elsewhere = temp.path().join("elsewhere");
    std::fs::write(
        originals.join("enabled"),
        serde_json::json!({ "roots": [&elsewhere] }).to_string(),
    )
    .unwrap();
    assert!(run_record(&originals, &file).success());
    assert!(file_names(&originals).iter().all(|name| name == "enabled"));

    std::fs::write(
        originals.join("enabled"),
        serde_json::json!({ "roots": [&elsewhere, temp.path()] }).to_string(),
    )
    .unwrap();
    assert!(run_record(&originals, &file).success());
    let names = file_names(&originals);
    assert!(
        names.iter().any(|name| name.ends_with(".json")),
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name.ends_with(".orig")),
        "{names:?}"
    );
    // What Solo reads (`terminal_view`'s originals): the note names the file,
    // says what became of it and when, and isn't read yet; the copy is the
    // file as it was. Solo's tests write notes of this shape by hand, so the
    // real program's is checked here.
    let note = names.iter().find(|name| name.ends_with(".json")).unwrap();
    let note: serde_json::Value =
        serde_json::from_slice(&std::fs::read(originals.join(note)).unwrap()).unwrap();
    assert_eq!(note["path"], serde_json::json!(file));
    assert_eq!(note["state"], "file");
    assert_eq!(note["ingested"], false);
    assert!(
        note["at_ms"]
            .as_u64()
            .is_some_and(|at_ms| at_ms > 1_500_000_000_000)
    );
    let copy = names.iter().find(|name| name.ends_with(".orig")).unwrap();
    assert_eq!(std::fs::read(originals.join(copy)).unwrap(), b"before");
}

/// A folder below one the hook keeps files in, that's snapshotted as a whole
/// (a nested repository, say), is left out.
#[test]
fn excluded_folders_are_left_out() {
    let temp = tempfile::tempdir().unwrap();
    let originals = temp.path().join("originals");
    std::fs::create_dir_all(&originals).unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let inside = temp.path().join("a.txt");
    let left_out = nested.join("b.txt");
    std::fs::write(&inside, "a").unwrap();
    std::fs::write(&left_out, "b").unwrap();
    std::fs::write(
        originals.join("enabled"),
        serde_json::json!({ "roots": [temp.path()], "excluded": [&nested] }).to_string(),
    )
    .unwrap();
    assert!(run_record(&originals, &left_out).success());
    assert!(file_names(&originals).iter().all(|name| name == "enabled"));
    assert!(run_record(&originals, &inside).success());
    assert!(file_names(&originals).len() > 1);
}

/// Whatever goes wrong, the hook exits successfully, so the agent's edit
/// isn't stopped; it logs why.
#[test]
fn failures_dont_stop_the_edit_and_are_logged() {
    let temp = tempfile::tempdir().unwrap();
    // The originals folder is below a file: nothing can be created there.
    let blocker = temp.path().join("blocker");
    std::fs::write(&blocker, "a file").unwrap();
    let file = temp.path().join("a.txt");
    std::fs::write(&file, "before").unwrap();
    assert!(run_record(&blocker.join("originals"), &file).success());

    // The switch is there, and the file can't be looked at: that's logged.
    let originals = temp.path().join("originals");
    std::fs::create_dir_all(&originals).unwrap();
    std::fs::write(
        originals.join("enabled"),
        serde_json::json!({ "roots": [temp.path()] }).to_string(),
    )
    .unwrap();
    if cfg!(windows) {
        let invalid = temp.path().join("bad?name.txt");
        assert!(run_record(&originals, &invalid).success());
        // Next to the terminal's folder, which goes when nothing needs it.
        let log = std::fs::read_to_string(temp.path().join("hook.log")).unwrap();
        assert!(log.contains("failed to read"), "{log}");
    }
    // Input that isn't an event at all.
    let status = Command::new(env!("CARGO_BIN_EXE_solo-agent-hook"))
        .arg("record")
        .env("SOLO_AGENT_ORIGINALS", &originals)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}
