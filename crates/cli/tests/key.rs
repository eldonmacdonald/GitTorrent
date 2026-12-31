//! Uses keys that are locked, with real daemons, the real `git` and no Tor.

mod common;

use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{Network, Node, PASSPHRASE, url};

const PROMPT: &str = "Passphrase of your GitTorrent identity: ";
const LOCKED: &str = "error: your key is locked";

/// Alice, her shared repo with something to push, and its URL. Her key is locked.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    alice.stop_daemon();
    commit(&alice, &repo);
    (alice, repo, url)
}

fn commit(node: &Node, repo: &Path) {
    node.git(
        repo,
        &["commit", "--quiet", "--allow-empty", "--message=new"],
    );
}

/// Pushes where git can't ask anything.
fn push(node: &Node, repo: &Path) -> (bool, String, String) {
    node.try_git(repo, &["push", "origin", "main"])
}

#[track_caller]
fn assert_locked(node: &Node, repo: &Path) {
    let (ok, _, error) = push(node, repo);
    assert!(!ok);
    assert!(error.contains(LOCKED), "{error}");
}

fn list(node: &Node, url: &str) -> String {
    node.git(node.home.path(), &["ls-remote", url])
}

fn main_of(node: &Node, repo: &Path) -> String {
    let hash = node.git(repo, &["rev-parse", "main"]);
    format!("{}\trefs/heads/main\n", hash.trim())
}

#[test]
fn create_and_unlock_ask_in_the_terminal_without_showing_the_passphrase() {
    let node = Node::without_identity(&Network::new());
    let home = node.home.path();
    let answers = [
        ("Nickname: ", "alice"),
        ("Passphrase: ", PASSPHRASE),
        ("The same passphrase again: ", PASSPHRASE),
        ("press Enter to skip this: ", ""),
    ];
    let (ok, shown) = node.in_terminal(home, "gittorrent identity create", &answers);
    assert!(ok, "{shown}");
    assert!(shown.contains("Created your identity."), "{shown}");
    assert!(!shown.contains(PASSPHRASE), "{shown}");

    let unlock = "gittorrent identity unlock";
    let (ok, shown) = node.in_terminal(home, unlock, &[("Passphrase: ", "wrong")]);
    assert!(!ok);
    assert!(shown.contains("error: the passphrase is wrong"), "{shown}");
    // Afterwards, the terminal shows what is typed again.
    let command = format!("{unlock}; stty -a");
    let (_, shown) = node.in_terminal(home, &command, &[("Passphrase: ", PASSPHRASE)]);
    assert!(shown.contains("Unlocked your key for 15 min"), "{shown}");
    assert!(!shown.contains(PASSPHRASE), "{shown}");
    assert!(shown.split_whitespace().any(|mode| mode == "echo"));
}

#[test]
fn init_asks_for_the_passphrase_and_shares_nothing_without_it() {
    let node = Node::without_identity(&Network::new());
    node.create_identity();
    let repo = node.repo("repo");
    node.assert_refuses(&repo, LOCKED);
    let init = "gittorrent init";
    let choice = ("Type squash, scrub or publish: ", "publish");
    let (ok, shown) = node.in_terminal(&repo, init, &[choice, (PROMPT, "wrong")]);
    assert!(!ok);
    assert!(shown.contains("error: the passphrase is wrong"), "{shown}");
    assert_eq!(node.stored_repos(), 0);

    let (ok, shown) = node.in_terminal(&repo, init, &[choice, (PROMPT, PASSPHRASE)]);
    assert!(ok, "{shown}");
    assert_eq!(node.stored_repos(), 1);
    // Printing the URL again needs no key.
    node.stop_daemon();
    node.share(&repo, &[]);
}

#[test]
fn push_asks_for_the_passphrase_and_a_wrong_one_changes_nothing() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = Node::without_identity(&network);
    let before = list(&alice, &url);

    let git_push = "git push origin main";
    let (ok, shown) = alice.in_terminal(&repo, git_push, &[(PROMPT, "wrong")]);
    assert!(!ok);
    assert!(shown.contains("error: the passphrase is wrong"), "{shown}");
    assert!(!shown.contains("Published"), "{shown}");
    assert_eq!(list(&bob, &url), before);
    // It is still locked.
    let (ok, shown) = alice.in_terminal(&repo, git_push, &[(PROMPT, "")]);
    assert!(!ok);
    assert!(shown.contains("passphrase can't be empty"), "{shown}");
    assert_eq!(list(&bob, &url), before);

    let (ok, shown) = alice.in_terminal(&repo, git_push, &[(PROMPT, PASSPHRASE)]);
    assert!(ok, "{shown}");
    assert!(shown.contains("Published the official state"), "{shown}");
    assert!(!shown.contains(PASSPHRASE), "{shown}");
    assert!(list(&bob, &url).contains(&main_of(&alice, &repo)));

    // Until it locks, the next push doesn't ask.
    commit(&alice, &repo);
    let (ok, shown) = alice.in_terminal(&repo, git_push, &[]);
    assert!(ok, "{shown}");
    assert!(!shown.contains(PROMPT), "{shown}");
    assert!(list(&bob, &url).contains(&main_of(&alice, &repo)));
}

#[test]
fn push_asks_only_when_it_has_something_to_sign() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    alice.git(&repo, &["push", "--dry-run", "origin", "main"]);
    let deleting = alice.try_git(&repo, &["push", "origin", ":main"]);
    assert!(!deleting.2.contains(LOCKED), "{}", deleting.2);
    alice.git(&repo, &["reset", "--quiet", "--hard", "HEAD~1"]);
    alice.git(&repo, &["push", "origin", "main"]);
}

#[test]
fn only_the_owner_can_read_the_keys_and_use_the_socket() {
    let network = Network::new();
    let node = Node::without_identity(&network);
    // The program can't count on the folder being private.
    fs::create_dir_all(node.data_dir()).unwrap();
    fs::set_permissions(node.data_dir(), Permissions::from_mode(0o755)).unwrap();
    node.create_identity();
    node.unlock();
    node.share(&node.repo("repo"), &[]);

    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&node.data_dir().join("identity")), 0o600);
    let socket = node.data_dir().join("daemon/socket");
    assert!(fs::metadata(&socket).unwrap().file_type().is_socket());
    assert_eq!(mode(&socket), 0o600);
    for entry in fs::read_dir(node.data_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_eq!(mode(&path), 0o700, "{}", path.display());
        }
    }
}

#[test]
fn a_copy_of_the_data_folder_cant_push_without_the_passphrase() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    // Even if the key is unlocked while the folder is copied.
    alice.unlock();
    let mallory = Node::without_identity(&network);
    fs::create_dir_all(mallory.data_dir().parent().unwrap()).unwrap();
    let copied = Command::new("cp")
        .arg("--recursive")
        .args([alice.data_dir(), mallory.data_dir()])
        .status();
    assert!(copied.unwrap().success());
    assert_eq!(mallory.fingerprint(), alice.fingerprint());

    let copy = mallory.home.path().join("copy");
    mallory.git(mallory.home.path(), &["clone", "--quiet", &url, "copy"]);
    commit(&mallory, &copy);
    let before = list(&alice, &url);
    assert_locked(&mallory, &copy);
    let answers = [(PROMPT, "guess")];
    let (ok, shown) = mallory.in_terminal(&copy, "git push origin main", &answers);
    assert!(!ok);
    assert!(shown.contains("error: the passphrase is wrong"), "{shown}");
    assert_eq!(list(&mallory, &url), before);
    assert_eq!(list(&alice, &url), before);

    // The copy was complete, because the passphrase is all that was missing.
    mallory.unlock();
    let (ok, _, error) = push(&mallory, &copy);
    assert!(ok, "{error}");
    // Alice's own key was unlocked all along.
    let (ok, _, error) = push(&alice, &repo);
    assert!(ok, "{error}");
}

/// Starts the daemon with minutes that last only this long.
fn start_with_minutes_of(node: &Node, minute: Duration) -> Child {
    node.stop_daemon();
    let mut daemon = node.command("gittorrent", node.home.path());
    daemon.env("GITTORRENT_TEST_MINUTE", minute.as_millis().to_string());
    let daemon = daemon.args(["daemon", "run"]).spawn().unwrap();
    // Nothing else may start one with ordinary minutes.
    while !node.status(&[]).contains("Daemon: running") {
        sleep(Duration::from_millis(10));
    }
    daemon
}

#[test]
fn the_key_locks_after_15_minutes_or_the_time_that_was_set() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    let minute = Duration::from_millis(400);
    let mut daemon = start_with_minutes_of(&alice, minute);

    let push_works = || {
        commit(&alice, &repo);
        let (ok, _, error) = push(&alice, &repo);
        assert!(ok, "{error}");
    };
    alice.unlock();
    let unlocked = Instant::now();
    push_works();
    // Using the key doesn't give it more time.
    sleep((minute * 15).saturating_sub(unlocked.elapsed()));
    commit(&alice, &repo);
    assert_locked(&alice, &repo);

    let set = |minutes: &str| {
        let (ok, output, error) = alice.gittorrent(&["config", "unlock-minutes", minutes], "");
        assert!(ok, "{error}");
        assert_eq!(output, format!("unlock-minutes {minutes}\n"));
    };
    set("100");
    alice.unlock();
    sleep(minute * 16);
    push_works();
    set("1");
    commit(&alice, &repo);
    assert_locked(&alice, &repo);
    // Then the next push asks again.
    set("100");
    let answers = [(PROMPT, PASSPHRASE)];
    let (ok, shown) = alice.in_terminal(&repo, "git push origin main", &answers);
    assert!(ok, "{shown}");
    push_works();
    alice.stop_daemon();
    daemon.wait().unwrap();
}

#[test]
fn the_key_locks_when_the_daemon_stops() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    alice.unlock();
    let (ok, _, error) = push(&alice, &repo);
    assert!(ok, "{error}");

    alice.stop_daemon();
    commit(&alice, &repo);
    assert_locked(&alice, &repo);
    let answers = [(PROMPT, PASSPHRASE)];
    let (ok, shown) = alice.in_terminal(&repo, "git push origin main", &answers);
    assert!(ok, "{shown}");
}

#[test]
fn everything_but_publishing_works_while_the_key_is_locked() {
    let network = Network::new();
    let (alice, repo, from_alice) = shared(&network);
    let bob = Node::new(&network);
    let bobs = bob.repo("bobs");
    let from_bob = url(&bob.share(&bobs, &[])).to_owned();

    // This starts Alice's daemon, which serves her repo.
    assert_locked(&alice, &repo);
    bob.git(bob.home.path(), &["clone", "--quiet", &from_alice, "copy"]);
    let (ok, _, error) = bob.try_git(&bob.home.path().join("copy"), &["fetch"]);
    assert!(ok, "{error}");

    let home = alice.home.path();
    alice.git(home, &["clone", "--quiet", &from_bob, "copy"]);
    commit(&bob, &bobs);
    bob.git(&bobs, &["push", "--quiet", "origin", "main"]);
    alice.git(&home.join("copy"), &["pull", "--quiet"]);
    assert_eq!(
        main_of(&alice, &home.join("copy")),
        main_of(&bob, &bobs),
        "a pull gets the newest commit"
    );
    // New commits still have her name.
    commit(&alice, &home.join("copy"));
    let author = alice.git(&home.join("copy"), &["log", "-1", "--format=%an <%ae>"]);
    let expected = format!("alice <{}@gittorrent.invalid>\n", alice.fingerprint());
    assert_eq!(author, expected);
    assert_locked(&alice, &repo);
}

#[test]
fn without_a_terminal_a_push_works_after_unlock() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let before = list(&alice, &url);
    // `setsid` starts git without a terminal, as some editors do.
    let push = || {
        let mut command = alice.command("setsid", &repo);
        command.env_remove("GIT_TERMINAL_PROMPT");
        let output = command.args(["--wait", "git", "push", "origin", "main"]);
        let output = output.output().unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        (output.status.success(), error)
    };
    let (ok, error) = push();
    assert!(!ok);
    assert!(error.contains(LOCKED), "{error}");
    assert!(error.contains("run this in a terminal: gittorrent identity unlock"));
    assert_eq!(list(&alice, &url), before);

    // An editor that was started in the background has a terminal, but reading from
    // it would stop git without a word.
    let background = "set -m; git push origin main & wait $!";
    let (ok, shown) = alice.in_terminal(&repo, background, &[]);
    assert!(!ok);
    assert!(shown.contains(LOCKED), "{shown}");
    assert!(!shown.contains(PROMPT), "{shown}");

    alice.unlock();
    let (ok, error) = push();
    assert!(ok, "{error}");
    assert!(list(&alice, &url).contains(&main_of(&alice, &repo)));
}
