//! Pushes commits and tags whose text can show who the user is, between nodes with real
//! daemons, the real `git` and no Tor. A push has to ask before it publishes any of that.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{Network, Node, PASSPHRASE, git_as, hash, url};

const PUSH: &str = "USER=real-user git push origin main";
const QUESTION: &str = "To publish all of this anyway, type yes: ";
const WARNING: &str = "warning: these commits and tags contain text";
const REFUSED: &str = "error: the answer wasn't 'yes', so nothing was published";

/// Alice, her shared repo and its URL.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    (alice, repo, url)
}

fn commit(node: &Node, repo: &Path, files: &[(&str, &str)], message: &str) {
    for (name, contents) in files {
        fs::write(repo.join(name), contents).unwrap();
        node.git(repo, &["add", name]);
    }
    let message = format!("--message={message}");
    node.git(repo, &["commit", "--quiet", "--allow-empty", &message]);
}

/// Runs a push without a terminal. Returns whether it worked, then what it printed.
fn push(node: &Node, repo: &Path, args: &[&str]) -> (bool, String) {
    let mut git = node.command("git", repo);
    let output = git
        .env("USER", "real-user")
        .args(["push", "origin"])
        .args(args)
        .output()
        .unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    (output.status.success(), error)
}

/// What the warning in this text says about each commit and tag.
fn warned(text: &str) -> Vec<&str> {
    let lines = text.lines().map(|line| line.trim_end_matches('\r'));
    lines.filter(|line| line.starts_with("  ")).collect()
}

fn short(node: &Node, repo: &Path, name: &str) -> String {
    hash(node, repo, name)[..12].to_owned()
}

#[test]
fn a_push_says_which_commit_shows_what_and_where() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = Node::without_identity(&network);
    let list = || bob.git(bob.home.path(), &["ls-remote", &url]);
    let before = list();

    let home = alice.home.path().to_str().unwrap();
    let file = format!("one\ntwo\n{home}/x\nreal@example.com\n");
    commit(
        &alice,
        &repo,
        &[("file", &file), ("real-user.txt", "")],
        "first\n\nby real-user, me@example.com\n\nCo-authored-by: Real <co@example.com>",
    );
    let first = short(&alice, &repo, "HEAD");
    commit(&alice, &repo, &[("file", "one\ntwo\n")], "nothing new");
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let host = host.trim().split('.').next().unwrap().to_lowercase();
    commit(&alice, &repo, &[("other", &host)], "last");
    let last = short(&alice, &repo, "HEAD");

    let (ok, error) = push(&alice, &repo, &["main"]);
    assert!(!ok);
    assert!(error.contains(WARNING), "{error}");
    let expected = [
        format!("  commit {first} (first):"),
        format!(
            "    added line file:3: your home folder {}",
            home.to_lowercase()
        ),
        "    message, line 3: your username real-user".to_owned(),
        "    filename real-user.txt: your username real-user".to_owned(),
        "    message, line 5: the identity trailer Co-authored-by: Real <co@example.com>"
            .to_owned(),
        "    message, line 3: the email address me@example.com".to_owned(),
        "    added line file:4: the email address real@example.com".to_owned(),
        format!("  commit {last} (last):"),
        format!("    added line other:1: this computer's name {host}"),
    ];
    // Many computers have such a name, so it shows nothing.
    let is_common = ["amnesia", "host", "localhost"].contains(&host.as_str());
    let count = if is_common { 7 } else { 9 };
    assert_eq!(warned(&error), expected[..count], "{error}");

    // Without a terminal, the push stops, also with these options.
    let reason = "error: nothing was published, because there is no terminal to ask in";
    assert!(error.contains(reason), "{error}");
    for option in ["--quiet", "--force", "--atomic"] {
        let (ok, error) = push(&alice, &repo, &[option, "main"]);
        assert!(!ok);
        assert!(error.contains(WARNING) && error.contains(reason), "{error}");
    }
    assert_eq!(list(), before);

    // Taking it all out is enough.
    alice.git(&repo, &["reset", "--quiet", "--hard", "HEAD~3"]);
    commit(&alice, &repo, &[("file", "one\n")], "clean");
    let (ok, error) = push(&alice, &repo, &["main"]);
    assert!(ok, "{error}");
    assert!(!error.contains("warning:"), "{error}");
    assert_ne!(list(), before);
}

#[test]
fn nothing_is_published_without_a_yes() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = Node::without_identity(&network);
    let list = || bob.git(bob.home.path(), &["ls-remote", &url]);
    let before = list();
    commit(&alice, &repo, &[("file", "real@example.com\n")], "new");
    // The question comes first, because the passphrase is of no use after a no.
    alice.stop_daemon();

    for answer in ["no", "", "y"] {
        let (ok, shown) = alice.in_terminal(&repo, PUSH, &[(QUESTION, answer)]);
        assert!(!ok, "{shown}");
        let (warning, after) = shown.split_once(QUESTION).unwrap();
        assert!(warning.contains(WARNING), "{shown}");
        assert!(warning.contains("added line file:1: "), "{shown}");
        assert!(after.contains(REFUSED), "{shown}");
        assert!(!shown.contains("Passphrase"), "{shown}");
        assert_eq!(list(), before);
    }

    let answers = [
        (QUESTION, "yes"),
        ("Passphrase of your GitTorrent identity: ", PASSPHRASE),
    ];
    let (ok, shown) = alice.in_terminal(&repo, PUSH, &answers);
    assert!(ok, "{shown}");
    assert!(shown.contains("Published the official state"), "{shown}");
    assert!(list().contains(&hash(&alice, &repo, "main")));

    // It is published now, so the next push doesn't ask about it again.
    commit(&alice, &repo, &[("file", "real@example.com\nx\n")], "more");
    let (ok, error) = push(&alice, &repo, &["main"]);
    assert!(ok, "{error}");
    assert!(!error.contains(WARNING), "{error}");
}

#[test]
fn gittorrent_addresses_and_what_is_published_cause_no_warning() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    // `init` publishes this as it is.
    commit(
        &alice,
        &repo,
        &[("real-user", "real@example.com\n")],
        "old real@example.com",
    );
    alice.git(&repo, &["branch", "copy"]);
    alice.share(&repo, &["--all"]);

    let ours = format!("alice <{}@gittorrent.invalid>", alice.fingerprint());
    commit(
        &alice,
        &repo,
        &[("AUTHORS", &ours), ("real-user", "real@example.com\nx\n")],
        &format!("by {ours}\n\nCo-authored-by: {ours}\nSigned-off-by: {ours}"),
    );
    // The nickname can be the same as the username.
    let push_as_alice = ["-c", "USER=alice git push origin main"];
    let output = alice.command("sh", &repo).args(push_as_alice).output();
    let output = output.unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{error}");
    assert!(!error.contains("warning: these"), "{error}");

    // Something can come back after its branch was replaced, or get another name.
    alice.git(&repo, &["switch", "--quiet", "--orphan", "new"]);
    commit(&alice, &repo, &[], "new");
    for refs in [
        &["--force", "new:main", ":copy", ":side", ":v1", ":v2"][..],
        &["copy:refs/heads/again"],
    ] {
        let (ok, error) = push(&alice, &repo, refs);
        assert!(ok, "{error}");
        assert!(!error.contains("warning: these"), "{error}");
    }
}

#[test]
fn tags_and_dry_runs_are_checked_too() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    let tag = [
        "tag",
        "--annotate",
        "news",
        "--message=x\n\nreal@example.com",
    ];
    alice.git_cleanly(&repo, &tag);
    let expected = [
        format!("  tag news ({}):", short(&alice, &repo, "news")),
        "    message, line 3: the email address real@example.com".to_owned(),
    ];
    let (ok, error) = push(&alice, &repo, &["news"]);
    assert!(!ok);
    assert_eq!(warned(&error), expected, "{error}");
    // This publishes nothing, so there is nothing to ask.
    let (ok, error) = push(&alice, &repo, &["--dry-run", "news"]);
    assert!(ok, "{error}");
    assert_eq!(warned(&error), expected, "{error}");
    let listed = alice.git(&repo, &["ls-remote", "origin", "news"]);
    assert_eq!(listed, "");

    // A commit that is refused anyway isn't worth a question.
    let real = [("GIT_AUTHOR_NAME", "Real Name")];
    let message = ["commit", "--allow-empty", "--message=a real@example.com"];
    git_as(&alice, &repo, &real, &message);
    let (ok, error) = push(&alice, &repo, &["main"]);
    assert!(!ok);
    assert!(error.contains("run: gittorrent scrub"), "{error}");
    assert!(!error.contains(WARNING), "{error}");
}
