//! Submits patches between nodes with real daemons, the real `git` and no Tor.
//! `test_peer.rs` does the same with patches that no honest node sends.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::{
    MADE_UP, NEW, NO_PATCHES, Network, Node, PASSPHRASE, clone, commit, entry, files, git_as, hash,
    list, send_now, start_daemon, stored, submit, submit_later, submitted, try_list, url, url_on,
    wait_until_known, wait_until_stored,
};
use gittorrent_core::records::{Patch, RepoId};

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
    assert!(!error.contains("official"), "{error}");
    assert_eq!([stored(&alice), stored(&bob), stored(&carol)], [0, 1, 0]);
    // Alice is the only one whom his node knows.
    send_now(&bob, submitted(&error));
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
fn each_unmerged_patch_is_listed_with_its_title_and_author() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    // Anyone can choose the same nickname.
    let carol = Node::without_identity(&network);
    carol.create_identity_as("Bob");
    carol.unlock();
    let carols = clone(&carol, &url, "copy");
    assert_eq!(list(&alice, &repo), NO_PATCHES);

    commit(&bob, &copy, "older");
    bob.git(
        &copy,
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--message=Improve it\n\nMore of it",
        ],
    );
    let by_bob = entry(&submit(&bob, &copy), "Improve it", &bob);
    commit(&carol, &carols, "Improve it");
    let by_carol = entry(&submit(&carol, &carols), "Improve it", &carol);
    commit(&alice, &repo, "Mine");
    // Her node has to know someone who can take it.
    alice.git(&repo, &["fetch", "--quiet", &url_on(&bob)]);
    let id = submit(&alice, &repo);
    let mine = entry(&id, "Mine", &alice);
    assert_ne!(bob.fingerprint(), carol.fingerprint());
    let listed = list(&alice, &repo);
    assert!(listed.starts_with("3 unmerged patches:\n\n"), "{listed}");
    for patch in [&by_bob, &by_carol, &mine] {
        assert!(listed.contains(patch), "{patch}{listed}");
    }
    assert!(!listed.contains("older") && !listed.contains("More of it"));

    // Alice's is merged once its commit is official, even if its branch is deleted later.
    bob.git(&copy, &["fetch", "--quiet"]);
    wait_until_stored(&bob, 3);
    assert!(list(&bob, &copy).contains(&mine));
    alice.git(
        &repo,
        &["push", "--quiet", "origin", "HEAD:refs/heads/topic"],
    );
    let assert_merged = |node: &Node, dir: &Path| {
        let listed = list(node, dir);
        assert!(listed.starts_with("2 unmerged patches:\n\n"), "{listed}");
        assert!(listed.contains(&by_bob) && listed.contains(&by_carol));
        assert!(!listed.contains(&id), "{listed}");
    };
    assert_merged(&alice, &repo);
    bob.git(&copy, &["fetch", "--quiet"]);
    assert_merged(&bob, &copy);
    alice.git(&repo, &["push", "--quiet", "origin", ":topic"]);
    assert_merged(&alice, &repo);

    // It reads what is stored, so it works without the daemon and doesn't start it.
    let before = list(&alice, &repo);
    alice.stop_daemon();
    assert_eq!(list(&alice, &repo), before);
    assert_eq!(alice.daemons(), Vec::<String>::new());
    // It also works in a folder of the repo.
    fs::create_dir(repo.join("folder")).unwrap();
    assert_eq!(list(&alice, &repo.join("folder")), before);

    // One that is damaged doesn't hide the others, and can be replaced.
    let damaged = by_bob.lines().next().unwrap().strip_prefix("Patch ");
    let repos = fs::read_dir(alice.data_dir().join("repos")).unwrap();
    let folder = repos.map(|repo| repo.unwrap().path()).next().unwrap();
    let record = folder.join("patches").join(damaged.unwrap());
    fs::write(&record, "damaged").unwrap();
    let listed = list(&alice, &repo);
    let problem = format!("  Problem: {} is damaged. ", record.display());
    assert!(listed.contains(&problem), "{listed}");
    assert!(listed.contains(&by_carol), "{listed}");
    fs::remove_file(record).unwrap();
    alice.git(&repo, &["fetch", "--quiet", &url_on(&bob)]);
    wait_until_stored(&alice, 3);
    assert_eq!(list(&alice, &repo), before);
}

#[test]
fn a_patch_from_while_the_maintainer_was_off_is_listed_once_they_are_back() {
    let network = Network::new();
    // Nodes tell each other about themselves with this, but none of them syncs in time.
    let node = |nickname| {
        let mut node = Node::without_identity(&network);
        node.sync = Some(1_000_000);
        node.create_identity_as(nickname);
        node.unlock();
        node
    };
    let (mut alice, bob, carol) = (node("Alice"), node("Bob"), node("Carol"));
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    clone(&carol, &url, "copy");
    wait_until_known(&alice, &carol);
    let copy = clone(&bob, &url, "copy");
    wait_until_known(&bob, &carol);
    alice.stop_daemon();
    commit(&bob, &copy, "While you were out");
    let patch = entry(&submit(&bob, &copy), "While you were out", &bob);
    wait_until_stored(&carol, 1);
    bob.stop_daemon();
    assert_eq!(list(&alice, &repo), NO_PATCHES);

    // Alice only starts her daemon.
    alice.sync = Some(300);
    start_daemon(&alice);
    wait_until_stored(&alice, 1);
    let listed = list(&alice, &repo);
    assert_eq!(listed, format!("1 unmerged patch:\n\n{patch}"));
    assert_eq!(bob.daemons(), Vec::<String>::new());
}

#[test]
fn control_characters_in_a_title_are_listed_as_plain_text() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    let title = "Red \u{1b}[31m\u{1b}[2J\r\u{7}\u{202e}\tit";
    let message = format!("--message={title}");
    bob.git(&copy, &["commit", "--quiet", "--allow-empty", &message]);
    let id = submit(&bob, &copy);
    let shown = r"Red \u{1b}[31m\u{1b}[2J\r\u{7}\u{202e}\tit";
    let expected = format!("1 unmerged patch:\n\n{}", entry(&id, shown, &bob));
    assert_eq!(list(&alice, &repo), expected);
    // It makes no difference if that is a terminal.
    let program = env!("CARGO_BIN_EXE_gittorrent");
    let (ok, screen) = alice.in_terminal(&repo, &format!("{program} patch list"), &[]);
    assert!(ok, "{screen}");
    assert_eq!(screen.replace("\r\n", "\n"), expected);
}

#[test]
fn patches_are_listed_for_the_repo_in_the_current_folder() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    commit(&bob, &copy, "new");
    let patch = entry(&submit(&bob, &copy), "new", &bob);

    let assert_fails = |dir: &Path, reason: &str| {
        let (ok, listed, error) = try_list(&alice, dir);
        assert!(!ok && listed.is_empty(), "{listed}");
        assert!(error.contains(reason), "{error}");
    };
    assert_fails(alice.home.path(), "this folder isn't in a git repo");
    let other = alice.repo("other");
    assert_fails(&other, "this repo has no GitTorrent remote");
    alice.git(&other, &["remote", "add", "web", "https://example.com/x"]);
    assert_fails(&other, "this repo has no GitTorrent remote");
    // Patches for another repo aren't listed.
    alice.share(&other, &[]);
    assert_eq!(list(&alice, &other), NO_PATCHES);

    // With several remotes, it says where each patch belongs. The same repo counts once.
    alice.git(&other, &["remote", "add", "first", &url]);
    alice.git(&other, &["remote", "add", "again", &url]);
    let listed = list(&alice, &other);
    let first = format!("Remote 'first': 1 unmerged patch:\n\n{patch}");
    assert!(listed.contains(&first), "{listed}");
    let none = format!("Remote 'origin': {NO_PATCHES}");
    assert!(listed.contains(&none), "{listed}");
    assert!(!listed.contains("again"), "{listed}");
    assert!(list(&alice, &repo).ends_with(&patch));

    // This node doesn't have it, so it can't tell whether there are patches.
    let unknown = format!("gittorrent://{}", "ab".repeat(32));
    alice.git(&other, &["remote", "add", "unknown", &unknown]);
    assert_fails(&other, "run: git fetch unknown");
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
    assert_eq!([stored(&alice), stored(&bob)], [0, 1]);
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
    submit_later(&alice, &repo);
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
    assert!(list(&alice, &repo).ends_with(&entry(&id, "new", &bob)));

    commit(&alice, &repo, "Mine");
    let id = submit_later(&alice, &repo);
    assert!(list(&alice, &repo).contains(&id));
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    assert!(!list(&alice, &repo).contains(&id));
}
