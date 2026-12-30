//! Runs the real program, with a temporary folder as the node's data folder.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Returns whether it succeeded, then what it printed to stdout and stderr.
fn gittorrent(data_dir: &Path, args: &[&str], input: &[u8]) -> (bool, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gittorrent"))
        .args(args)
        .env("GITTORRENT_HOME", data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Writing fails if the program stops without reading, which is fine.
    let _ = child.stdin.take().unwrap().write_all(input);
    let output = child.wait_with_output().unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn create(data_dir: &Path, nickname: &[u8]) -> (bool, String, String) {
    gittorrent(data_dir, &["identity", "create"], nickname)
}

fn show(data_dir: &Path) -> (bool, String, String) {
    gittorrent(data_dir, &["identity", "show"], b"")
}

#[test]
fn create_warns_about_reuse_and_show_prints_the_same_identity() {
    let node = tempfile::tempdir().unwrap();
    let (ok, created, _) = create(node.path(), b"alice\n");
    assert!(ok);
    assert!(created.contains("don't use anywhere else"), "{created}");

    let (ok, shown, _) = show(node.path());
    assert!(ok);
    assert!(shown.starts_with("Nickname:    alice\nFingerprint: "));
    assert!(created.ends_with(&shown), "{created}\n{shown}");
}

#[test]
fn show_names_the_create_command_before_an_identity_exists() {
    let node = tempfile::tempdir().unwrap();
    let (ok, _, error) = show(node.path());
    assert!(!ok);
    assert!(error.contains("no identity yet"), "{error}");
    assert!(error.contains("gittorrent identity create"), "{error}");
}

#[test]
fn the_same_nickname_on_another_node_has_another_fingerprint() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    assert!(create(a.path(), b"alice\n").0);
    assert!(create(b.path(), b"alice\n").0);
    assert_ne!(show(a.path()).1, show(b.path()).1);
}

#[test]
fn creating_again_keeps_the_existing_identity() {
    let node = tempfile::tempdir().unwrap();
    assert!(create(node.path(), b"alice\n").0);
    let before = show(node.path());

    let (ok, output, error) = create(node.path(), b"bob\n");
    assert!(!ok);
    assert!(error.contains("already exists"), "{error}");
    assert!(!output.contains("Choose a nickname"), "{output}");
    assert_eq!(show(node.path()), before);
}

#[test]
fn a_refused_nickname_gives_the_reason_and_creates_nothing() {
    let node = tempfile::tempdir().unwrap();
    for (nickname, reason) in [
        (&b""[..], "at least 1 character"),
        (b"\n", "at least 1 character"),
        (b"alice \n", "start and end with a letter or number"),
        (b"al\xffice\n", "can't contain"),
        (b"abcdefghijklmnopqrstuvwxyz1234567\n", "at most 32"),
    ] {
        let (ok, _, error) = create(node.path(), nickname);
        assert!(!ok);
        assert!(error.contains(reason), "{error}");
    }
    assert!(!show(node.path()).0);
}
