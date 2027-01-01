//! Submits patches between nodes with real daemons, the real `git` and no Tor.
//! `test_peer.rs` does the same with patches that no honest node sends.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::{MADE_UP, Network, Node, PASSPHRASE, git_as, hash, url};
use gittorrent_core::records::{Patch, RepoId};

const NEW: &str = "HEAD:refs/patches/new";

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    node.home.path().join(folder)
}

fn commit(node: &Node, repo: &Path, contents: &str) {
    fs::write(repo.join("file"), contents).unwrap();
    node.git(repo, &["add", "file"]);
    node.git(repo, &["commit", "--quiet", "--message", contents]);
}

/// Alice with her shared repo, its URL, and Bob with a clone of it.
fn shared(network: &Network) -> (Node, PathBuf, String, Node, PathBuf) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    let bob = Node::without_identity(network);
    bob.create_identity_as("Bob");
    bob.unlock();
    let copy = clone(&bob, &url, "copy");
    (alice, repo, url, bob, copy)
}

/// Starts a daemon that stops before the test ends.
fn start_daemon(node: &Node) {
    let mut daemon = node.start_daemon();
    while !node.status(&[]).starts_with("Daemon: running") {
        assert!(daemon.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(10));
    }
    thread::spawn(move || daemon.wait());
}

/// Submits the current commit, and returns the ID that this prints.
#[track_caller]
fn submit(node: &Node, repo: &Path) -> String {
    let (ok, output, error) = node.try_git(repo, &["push", "origin", NEW]);
    assert!(ok, "{output}{error}");
    assert!(error.contains("HEAD -> refs/patches/new"), "{error}");
    let id = error.lines().find_map(|line| {
        line.strip_prefix("Submitted the patch ")?
            .strip_suffix('.')
            .map(str::to_owned)
    });
    id.expect(&error)
}

/// How many patches this node says that it has for its only repo.
fn stored(node: &Node) -> usize {
    let status = node.status(&[]);
    let mut lines = status.lines();
    let count = lines.find_map(|line| line.strip_prefix("  Stored patches:  "));
    count.expect(&status).parse().unwrap()
}

#[track_caller]
fn wait_until_stored(node: &Node, count: usize) {
    let start = Instant::now();
    while stored(node) != count {
        let status = node.status(&[]);
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Everything that a node has saved for the patches of its only repo.
fn files(node: &Node) -> BTreeMap<String, Vec<u8>> {
    let repo = fs::read_dir(node.data_dir().join("repos")).unwrap().next();
    let Ok(files) = fs::read_dir(repo.unwrap().unwrap().path().join("patches")) else {
        return BTreeMap::new();
    };
    let files = files.map(|file| file.unwrap());
    let read = files.map(|file| {
        let name = file.file_name().into_string().unwrap();
        (name, fs::read(file.path()).unwrap())
    });
    read.collect()
}

fn patch(node: &Node, url: &str, id: &str) -> Patch {
    let (_, rest) = url.split_once("//").unwrap();
    let repo = RepoId::parse(rest.split('?').next().unwrap()).unwrap();
    Patch::verify(&files(node)[id], repo).unwrap()
}

/// Checks that a push fails for this reason, and that nobody gets anything.
#[track_caller]
fn assert_refused(node: &Node, repo: &Path, push: &[&str], reason: &str) {
    let official = || node.git(repo, &["ls-remote", "origin"]);
    let (before, count) = (official(), stored(node));
    let (ok, output, error) = node.try_git(repo, &[&["push", "origin"], push].concat());
    assert!(!ok, "{push:?}: {output}{error}");
    assert!(error.contains(reason), "{push:?}: {error}");
    assert!(!error.contains("Submitted"), "{push:?}: {error}");
    assert_eq!(official(), before, "{push:?}");
    assert_eq!(stored(node), count, "{push:?}");
}

#[test]
fn a_patch_is_stored_by_other_nodes_and_changes_nothing_official() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    let carol = Node::without_identity(&network);
    let carols = clone(&carol, &url, "copy");
    let official = || {
        let list = |node: &Node, dir: &Path| node.git(dir, &["ls-remote", "origin"]);
        let state = |node: &Node| {
            let status = node.status(&[]);
            let mut lines = status.lines();
            let state = lines.find(|line| line.starts_with("  Official state:"));
            state.expect(&status).to_owned()
        };
        let lists = [
            list(&alice, &repo),
            list(&bob, &copy),
            list(&carol, &carols),
        ];
        (lists, [&alice, &bob, &carol].map(state))
    };
    let before = official();
    for node in [&alice, &bob, &carol] {
        assert_eq!(stored(node), 0);
    }

    commit(&bob, &copy, "one");
    commit(&bob, &copy, "Improve everything");
    let (_, _, error) = bob.try_git(&copy, &["push", "origin", NEW]);
    // Alice is the only one whom his node knows.
    let elsewhere = "Another computer has this patch too now";
    assert!(error.contains(elsewhere), "{error}");
    assert!(!error.contains("official state"), "{error}");
    assert_eq!([stored(&alice), stored(&bob), stored(&carol)], [1, 1, 0]);
    assert_eq!(official(), before);

    // It says who made it and what is in it, and is the same everywhere.
    let saved = files(&bob);
    assert_eq!(files(&alice), saved);
    let id = saved.keys().find(|name| !name.contains('.')).unwrap();
    assert_eq!(id.len(), 64);
    let patch = patch(&alice, &url, id);
    assert_eq!(patch.id().to_string(), *id);
    assert_eq!(patch.author.to_string(), bob.fingerprint());
    assert_eq!(patch.nickname, "Bob");
    assert_eq!(patch.title, "Improve everything");
    assert_eq!(patch.revision, 1);
    assert_eq!(patch.head, hash(&bob, &copy, "HEAD"));
    assert_eq!(patch.base, [hash(&bob, &copy, "origin/main")]);

    // Alice passes it on while bob is away, to an old clone and to a new one.
    bob.stop_daemon();
    carol.git(&carols, &["fetch", "--quiet"]);
    wait_until_stored(&carol, 1);
    assert_eq!(files(&carol), saved);
    let dave = Node::without_identity(&network);
    let daves = clone(&dave, &url, "copy");
    wait_until_stored(&dave, 1);
    // It isn't in anyone's git repo.
    let find = |node: &Node, dir: &Path| node.try_git(dir, &["cat-file", "-e", &patch.head]).0;
    assert!(find(&bob, &copy) && !find(&dave, &daves) && !find(&alice, &repo));

    // The next one is another patch, even if it has the same commits.
    bob.unlock();
    let second = submit(&bob, &copy);
    assert_ne!(second, *id);
    assert_eq!([stored(&alice), stored(&bob)], [2, 2]);
    assert_eq!(official(), before);
    // They are still there after a restart.
    alice.stop_daemon();
    assert_eq!(stored(&alice), 2);
    for node in [&alice, &carol, &dave] {
        let status = node.status(&[]);
        assert!(!status.contains("dropped"), "{status}");
    }
}

#[test]
fn a_node_that_was_off_gets_patches_when_it_syncs() {
    let network = Network::new();
    let (mut alice, repo, url, bob, copy) = shared(&network);
    let mut carol = Node::without_identity(&network);
    clone(&carol, &url, "copy");
    // Without bob, his patch can come only from alice, and she has nothing to sync.
    carol.stop_daemon();
    commit(&bob, &copy, "new");
    submit(&bob, &copy);
    bob.stop_daemon();
    carol.sync = Some(300);
    start_daemon(&carol);
    wait_until_stored(&carol, 1);
    assert_eq!(files(&carol), files(&alice));

    // A founder's node looks for patches too, once it knows someone.
    alice.stop_daemon();
    let start = Instant::now();
    bob.unlock();
    commit(&bob, &copy, "newer");
    let (ok, _, error) = bob.try_git(&copy, &["push", &url, NEW]);
    assert!(!ok, "{error}");
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(stored(&bob), 1);
    alice.sync = Some(300);
    alice.git(&repo, &["ls-remote", "origin"]);
    submit(&bob, &copy);
    wait_until_stored(&alice, 2);
    wait_until_stored(&carol, 2);
}

#[test]
fn a_patch_that_nobody_could_take_is_given_to_whoever_asks() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    // Alice knows where bob is, because she asks him for the repo.
    let status = bob.status(&[]);
    let mut lines = status.lines();
    let at_bob = lines.find_map(|line| line.strip_prefix("  URL: ")).unwrap();
    let (_, at_bob) = at_bob.split_once("?peer=").unwrap();
    let origin = alice.git(&repo, &["remote", "get-url", "origin"]);
    let both = format!("{}&peer={at_bob}", origin.trim());
    alice.git(&repo, &["remote", "set-url", "origin", &both]);

    // Her node can't write there, so it stores nothing.
    commit(&bob, &copy, "new");
    let folder = alice.data_dir().join("repos");
    let repo_folder = fs::read_dir(folder).unwrap().next().unwrap().unwrap();
    let blocked = repo_folder.path().join("patches");
    fs::write(&blocked, "").unwrap();
    let (ok, _, error) = bob.try_git(&copy, &["push", "origin", NEW]);
    assert!(ok, "{error}");
    let only_here = "Only this computer has this patch so far";
    assert!(error.contains(only_here), "{error}");
    fs::remove_file(blocked).unwrap();
    assert_eq!(stored(&alice), 0);

    alice.git(&repo, &["fetch", "--quiet"]);
    wait_until_stored(&alice, 1);
    assert_eq!(files(&alice), files(&bob));
}

#[test]
fn a_patch_needs_an_identity() {
    let network = Network::new();
    let (alice, _, url, ..) = shared(&network);
    let reader = Node::without_identity(&network);
    let copy = clone(&reader, &url, "reader");
    commit(&reader, &copy, "new");
    let reason = "To create one, run: gittorrent identity create";
    assert_refused(&reader, &copy, &[NEW], reason);
    assert_eq!(stored(&alice), 0);

    // The commit is from before that, so it has to be cleaned.
    reader.create_identity_as("Reader");
    reader.unlock();
    assert_refused(&reader, &copy, &[NEW], "run: gittorrent scrub");
    scrub(&reader, &copy);
    submit(&reader, &copy);
    assert_eq!(stored(&alice), 1);
}

fn scrub(node: &Node, repo: &Path) {
    let mut scrub = node.command(env!("CARGO_BIN_EXE_gittorrent"), repo);
    let output = scrub.arg("scrub").output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn a_patch_with_identifying_commits_is_rejected() {
    let network = Network::new();
    let (alice, _, _, bob, copy) = shared(&network);
    common::create_signing_key(&bob);
    let start = hash(&bob, &copy, "HEAD");
    let own = (
        bob.nickname(),
        format!("{}@gittorrent.invalid", bob.fingerprint()),
    );
    let own = [
        ("GIT_AUTHOR_NAME", own.0.as_str()),
        ("GIT_AUTHOR_EMAIL", own.1.as_str()),
        ("GIT_COMMITTER_NAME", own.0.as_str()),
        ("GIT_COMMITTER_EMAIL", own.1.as_str()),
    ];
    let commit = ["commit", "--quiet", "--allow-empty", "--message=revealing"];
    let signed = [&commit[..], &["--gpg-sign"]].concat();
    for (variables, args, reason) in [
        (&MADE_UP[..], &commit[..], "Made Up <made-up@example.com>"),
        (
            &[("GIT_AUTHOR_DATE", "2026-01-01T12:34:56Z")],
            &commit,
            "an exact time",
        ),
        (
            &[("GIT_COMMITTER_DATE", "2026-01-01T00:00:00+0530")],
            &commit,
            "the timezone +0530",
        ),
        (&[], &signed, "a signature"),
    ] {
        let variables = [&own[..], variables].concat();
        git_as(&bob, &copy, &variables, args);
        // A clean commit on top doesn't hide it.
        bob.git(
            &copy,
            &["commit", "--quiet", "--allow-empty", "--message=ok"],
        );
        let revealing = hash(&bob, &copy, "HEAD~");
        let expected = format!("  commit {} (revealing): ", &revealing[..12]);
        assert_refused(&bob, &copy, &[NEW], &expected);
        assert_refused(&bob, &copy, &[NEW], reason);
        assert_refused(&bob, &copy, &[NEW], "run: gittorrent scrub");
        assert_eq!(stored(&alice), 0);
        bob.git(&copy, &["reset", "--quiet", "--hard", &start]);
    }

    git_as(&bob, &copy, &MADE_UP, &commit);
    scrub(&bob, &copy);
    submit(&bob, &copy);
    assert_eq!(stored(&alice), 1);
}

#[test]
fn a_patch_with_identifying_text_needs_a_yes() {
    let network = Network::new();
    let (alice, _, _, bob, copy) = shared(&network);
    commit(&bob, &copy, "mail real@example.com");
    let warning = "added line file:1: the email address real@example.com";
    assert_refused(&bob, &copy, &[NEW], warning);
    assert_refused(&bob, &copy, &[NEW], "there is no terminal to ask in");

    let push = format!("git push origin {NEW}");
    let question = "To publish all of this anyway, type yes: ";
    let (ok, shown) = bob.in_terminal(&copy, &push, &[(question, "no")]);
    assert!(!ok && shown.contains(warning), "{shown}");
    assert_eq!([stored(&alice), stored(&bob)], [0, 0]);

    // The passphrase is needed only after that.
    bob.stop_daemon();
    let passphrase = "Passphrase of your GitTorrent identity: ";
    let answers = [(question, "yes"), (passphrase, PASSPHRASE)];
    let (ok, shown) = bob.in_terminal(&copy, &push, &answers);
    assert!(ok && shown.contains("Submitted the patch "), "{shown}");
    assert_eq!([stored(&alice), stored(&bob)], [1, 1]);
}

#[test]
fn only_a_new_patch_with_new_commits_can_be_submitted() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    let nothing = "there is nothing to submit, because all of this is official";
    assert_refused(&bob, &copy, &[NEW], nothing);
    assert_refused(&bob, &copy, &["v1:refs/patches/new"], nothing);

    commit(&bob, &copy, "new");
    bob.git_cleanly(&copy, &["tag", "--annotate", "v3", "--message=third"]);
    let only_new = "only a new patch can be submitted";
    let id = "ab".repeat(32);
    let old = format!("HEAD:refs/patches/{id}");
    assert_refused(&bob, &copy, &[&old], only_new);
    let by_itself = "a patch has to be submitted by itself";
    for (push, reason) in [
        (&["v3:refs/patches/new"][..], "and this is a tag"),
        (&["HEAD^{tree}:refs/patches/new"], "and this is a tree"),
        (&[NEW, "HEAD:refs/heads/side"], by_itself),
        (&[NEW, "v3"], by_itself),
    ] {
        assert_refused(&bob, &copy, push, reason);
    }
    // Bob isn't a maintainer, but the error says what he can do instead.
    assert_refused(&bob, &copy, &["HEAD:main"], "push them to refs/patches/new");

    // This only shows what would happen.
    let dry_run = ["push", "--dry-run", "origin", NEW];
    let (ok, _, error) = bob.try_git(&copy, &dry_run);
    assert!(ok && !error.contains("Submitted"), "{error}");
    assert_eq!([stored(&alice), stored(&bob)], [0, 0]);

    // A maintainer can submit one too.
    commit(&alice, &repo, "by alice");
    submit(&alice, &repo);
    assert_eq!(stored(&alice), 1);
}

#[test]
fn a_patch_contains_only_what_isnt_official() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    // Bob doesn't have this yet, and the patch doesn't need it.
    commit(&alice, &repo, "official");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let start = hash(&bob, &copy, "HEAD");
    bob.git(&copy, &["switch", "--quiet", "--create", "topic"]);
    bob.git(
        &copy,
        &["commit", "--quiet", "--allow-empty", "--message=topic"],
    );
    let id = submit(&bob, &copy);
    assert_eq!(stored(&alice), 1);
    assert_eq!(patch(&bob, &url, &id).base, [start]);

    // After a merge, it builds on the newest commit of each branch.
    bob.git(&copy, &["fetch", "--quiet"]);
    bob.git(&copy, &["merge", "--quiet", "--no-edit", "origin/main"]);
    let id = submit(&bob, &copy);
    assert_eq!(stored(&alice), 2);
    let main = hash(&alice, &repo, "main");
    let merged = patch(&alice, &url, &id);
    assert_eq!(merged.base, [main]);

    // Together with what is official, the pack has everything.
    let pack = &files(&alice)[&format!("{}.pack", merged.pack)];
    let path = alice.home.path().join("patch.pack");
    fs::write(&path, pack).unwrap();
    let mut import = alice.command("git", &repo);
    import.args(["index-pack", "--strict", "--fix-thin", "--stdin"]);
    let import = import.stdin(fs::File::open(path).unwrap()).output();
    assert!(import.unwrap().status.success());
    alice.git(&repo, &["rev-list", "--objects", &merged.head]);
    let log = |node: &Node, dir: &Path| {
        let range = format!("{}..{}", merged.base[0], merged.head);
        node.git(dir, &["log", "--format=raw", "--stat", &range])
    };
    assert_eq!(log(&alice, &repo), log(&bob, &copy));

    // A history of its own has no base.
    bob.git(&copy, &["switch", "--quiet", "--orphan", "alone"]);
    bob.git(
        &copy,
        &["commit", "--quiet", "--allow-empty", "--message=alone"],
    );
    let id = submit(&bob, &copy);
    assert_eq!(patch(&alice, &url, &id).base, Vec::<String>::new());
}

#[test]
fn a_node_that_is_behind_stores_a_patch_once_it_has_what_it_builds_on() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    let carol = Node::without_identity(&network);
    let carols = clone(&carol, &url, "copy");
    carol.stop_daemon();
    commit(&alice, &repo, "official");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    bob.git(&copy, &["pull", "--quiet"]);
    bob.git(
        &copy,
        &["commit", "--quiet", "--allow-empty", "--message=new"],
    );

    // Bob offers it to carol, whose node still has the first state.
    let status = carol.status(&[]);
    let mut lines = status.lines();
    let at_carol = lines.find_map(|line| line.strip_prefix("  URL: ")).unwrap();
    let (_, at_carol) = at_carol.split_once("?peer=").unwrap();
    let to_carol = format!("{url}&peer={at_carol}");
    bob.git(&copy, &["remote", "set-url", "origin", &to_carol]);
    start_daemon(&carol);
    submit(&bob, &copy);
    thread::sleep(Duration::from_millis(500));
    assert_eq!([stored(&alice), stored(&carol)], [1, 0]);
    // Nobody did anything wrong.
    let status = carol.status(&[]);
    assert!(status.contains("Recent problems: none"), "{status}");

    carol.git(&carols, &["fetch", "--quiet"]);
    wait_until_stored(&carol, 1);
}

#[test]
fn a_patch_can_be_submitted_after_the_nodes_data_was_deleted() {
    let network = Network::new();
    let (alice, _, url, bob, copy) = shared(&network);
    commit(&bob, &copy, "new");
    let id = url.split_once("//").unwrap().1.split('?').next().unwrap();
    let (ok, _, error) = bob.gittorrent(&["unseed", id], "yes\n");
    assert!(ok, "{error}");
    assert_eq!(bob.stored_repos(), 0);
    submit(&bob, &copy);
    assert_eq!([stored(&alice), stored(&bob)], [1, 1]);
    // Unseeding deletes patches too.
    let (ok, _, error) = bob.gittorrent(&["unseed", id], "yes\n");
    assert!(ok, "{error}");
    assert_eq!(bob.stored_repos(), 0);
}

#[test]
fn repos_with_sha256_hashes_can_get_patches() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo_with("repo", &["init", "--object-format=sha256"]);
    let url = url(&alice.share(&repo, &[])).to_owned();
    let bob = Node::new(&network);
    let copy = clone(&bob, &url, "copy");
    commit(&bob, &copy, "new");
    let id = submit(&bob, &copy);
    assert_eq!(patch(&alice, &url, &id).head.len(), 64);
}
