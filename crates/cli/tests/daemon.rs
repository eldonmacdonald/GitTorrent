//! Checks `gittorrent daemon` with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::{Network, Node, url};

const STOPPED: &str = "Stopped the daemon. ";
const WASNT_RUNNING: &str = "The daemon isn't running.\n";
const NEXT_LOGIN: &str = "It also starts when you next log in.";

/// Runs `gittorrent daemon` with these arguments, which must work.
#[track_caller]
fn daemon(node: &Node, args: &[&str]) -> String {
    let (ok, output, error) = node.gittorrent(&[&["daemon"], args].concat(), "");
    assert!(ok, "{error}");
    assert_eq!(error, "");
    output
}

/// The lines of `gittorrent status` that say which repos there are, and where.
fn repos(status: &str) -> Vec<&str> {
    let is_repo = |line: &&str| line.starts_with("Repo ") || line.starts_with("  URL: ");
    status.lines().filter(is_repo).collect()
}

#[test]
fn a_stopped_daemon_stays_off_until_a_command_needs_it() {
    let network = Network::new();
    let founder = Node::new(&network);
    let repo = founder.repo("repo");
    let url = url(&founder.share(&repo, &[])).to_owned();
    founder.share(&founder.repo("other"), &[]);
    let before = founder.status(&[]);
    assert_eq!(repos(&before).len(), 4, "{before}");

    let output = daemon(&founder, &["stop"]);
    assert!(output.starts_with(STOPPED), "{output}");
    assert!(!output.contains(NEXT_LOGIN), "{output}");
    // It has ended by the time that the command does.
    assert!(founder.daemons().is_empty());
    let status = founder.status(&[]);
    assert!(status.starts_with("Daemon: not running."), "{status}");
    assert_eq!(repos(&status), repos(&before));
    let reader = Node::without_identity(&network);
    let clone = |folder| reader.try_git(reader.home.path(), &["clone", &url, folder]);
    let (ok, _, error) = clone("failed");
    assert!(!ok);
    assert!(error.contains("error: couldn't reach anyone"), "{error}");
    assert!(daemon(&founder, &["stop"]).starts_with(WASNT_RUNNING));
    assert!(founder.daemons().is_empty());

    founder.git(&repo, &["fetch"]);
    assert_eq!(founder.daemons().len(), 1);
    let status = founder.status(&[]);
    assert!(status.starts_with("Daemon: running\n"), "{status}");
    assert_eq!(repos(&status), repos(&before));
    let (ok, _, error) = clone("copy");
    assert!(ok, "{error}");
}

#[test]
fn stopping_a_node_that_was_never_used_leaves_nothing_behind() {
    let node = Node::without_identity(&Network::new());
    assert!(daemon(&node, &["stop"]).starts_with(WASNT_RUNNING));
    assert!(!node.data_dir().exists());
}

#[test]
fn only_the_daemon_of_the_same_data_folder_stops() {
    let network = Network::new();
    let (one, other) = (Node::new(&network), Node::new(&network));
    assert!(daemon(&one, &["stop"]).starts_with(STOPPED));
    assert!(one.daemons().is_empty());
    assert_eq!(other.daemons().len(), 1);
}

#[test]
fn a_daemon_can_be_stopped_at_any_time_after_its_start() {
    let node = Node::without_identity(&Network::new());
    for _ in 0..5 {
        let mut process = node.start_daemon();
        // Until it has locked its file, nothing shows that it is there.
        while !daemon(&node, &["stop"]).starts_with(STOPPED) {
            assert!(process.try_wait().unwrap().is_none());
        }
        assert!(process.wait().unwrap().success());
    }
}

/// Every file of a service that is in the usual folder of this node's user.
fn service_files(node: &Node) -> Vec<String> {
    let mut find = node.command("find", node.home.path());
    let output = find
        .args([".", "-name", "*.service"])
        .output()
        .unwrap()
        .stdout;
    let output = String::from_utf8(output).unwrap();
    let mut files: Vec<_> = output.lines().map(str::to_owned).collect();
    files.sort();
    files
}

#[test]
fn autostart_is_off_until_it_is_turned_on() {
    let network = Network::new();
    let node = Node::new(&network);
    node.share(&node.repo("repo"), &[]);
    assert_eq!(service_files(&node), [""; 0]);

    if !Path::new("/run/systemd/system").exists() {
        let (ok, _, error) = node.gittorrent(&["daemon", "autostart", "on"], "");
        assert!(!ok);
        assert!(
            error.contains("only on computers that use systemd"),
            "{error}"
        );
        assert_eq!(service_files(&node), [""; 0]);
        return;
    }
    for _ in 0..2 {
        let output = daemon(&node, &["autostart", "on"]);
        assert!(output.starts_with("From your next login on"), "{output}");
        assert_eq!(
            service_files(&node),
            [
                "./.config/systemd/user/default.target.wants/gittorrent.service",
                "./.config/systemd/user/gittorrent.service",
            ]
        );
    }
    let service = node
        .home
        .path()
        .join(".config/systemd/user/gittorrent.service");
    let mut verify = Command::new("systemd-analyze");
    let verified = verify.args(["--user", "verify"]).arg(&service).output();
    let verified = verified.unwrap();
    let problems = String::from_utf8_lossy(&verified.stderr);
    // It can also mention problems of other services.
    assert!(verified.status.success(), "{problems}");
    assert!(!problems.contains("gittorrent.service"), "{problems}");
    let content = fs::read_to_string(service).unwrap();
    let data_dir = node.data_dir();
    assert!(content.contains(data_dir.to_str().unwrap()), "{content}");

    // It changes nothing about the daemon that is running.
    assert_eq!(node.daemons().len(), 1);
    let output = daemon(&node, &["stop"]);
    assert!(output.contains(NEXT_LOGIN), "{output}");
    for _ in 0..2 {
        daemon(&node, &["autostart", "off"]);
        assert_eq!(service_files(&node), [""; 0]);
    }
    assert!(!daemon(&node, &["stop"]).contains(NEXT_LOGIN));
    assert!(node.daemons().is_empty());
}
