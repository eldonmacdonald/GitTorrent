//! Pushes to repos of nodes with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{Network, Node, url};

/// Clones into a new folder, which must succeed and leave a repo without problems.
fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    let copy = node.home.path().join(folder);
    node.git(&copy, &["fsck", "--full", "--strict"]);
    copy
}

fn commit(node: &Node, repo: &Path, contents: &str) {
    fs::write(repo.join("file"), contents).unwrap();
    node.git(repo, &["add", "file"]);
    node.git(repo, &["commit", "--quiet", "--message", contents]);
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// What this node's status says about the official state of its only repo.
fn official(node: &Node) -> String {
    let status = node.status(&[]);
    let mut lines = status.lines();
    let line = lines.find_map(|line| line.strip_prefix("  Official state:  "));
    line.expect(&status).to_owned()
}

/// Checks that a push fails for this reason, and changes nothing for anyone.
#[track_caller]
fn assert_refused(node: &Node, repo: &Path, push: &[&str], reason: &str) {
    let list = || node.git(repo, &["ls-remote", "origin"]);
    let (before, state) = (list(), official(node));
    let (ok, output, error) = node.try_git(repo, &[&["push"], push].concat());
    assert!(!ok, "{push:?}: {output}{error}");
    assert!(error.contains(reason), "{push:?}: {error}");
    assert_eq!(list(), before, "{push:?}");
    assert_eq!(official(node), state, "{push:?}");
}

/// Alice, her shared repo with the branch `main` and the tag `v1`, and its URL.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    (alice, repo, url)
}

#[test]
fn a_fresh_clone_has_the_pushed_commits_and_a_higher_state_number() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = Node::without_identity(&network);
    clone(&bob, &url, "before");
    let signed = |number| format!("number {number}, signed by {}", alice.fingerprint());
    assert_eq!(official(&bob), signed(1));

    commit(&alice, &repo, "one");
    commit(&alice, &repo, "two");
    let (ok, _, error) = alice.try_git(&repo, &["push", "origin", "main"]);
    assert!(ok, "{error}");
    assert!(
        error.contains("Published the official state number 2."),
        "{error}"
    );
    assert!(error.contains("main -> main"), "{error}");
    let main = hash(&alice, &repo, "main");
    assert_eq!(hash(&alice, &repo, "origin/main"), main);
    assert_eq!(official(&alice), signed(2));

    let copy = clone(&bob, &url, "after");
    assert_eq!(official(&bob), signed(2));
    let log = |node: &Node, dir| node.git(dir, &["log", "--format=raw", "--stat"]);
    assert_eq!(log(&bob, &copy), log(&alice, &repo));
    assert_eq!(fs::read_to_string(copy.join("file")).unwrap(), "two");

    // Every push builds on those before it, also after a restart.
    alice.stop_daemon();
    alice.unlock();
    commit(&alice, &repo, "three");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let copy = clone(&bob, &url, "last");
    assert_eq!(official(&bob), signed(3));
    assert_eq!(hash(&bob, &copy, "HEAD"), hash(&alice, &repo, "main"));

    // Older clones can get all of it too.
    let before = bob.home.path().join("before");
    bob.git(&before, &["pull", "--quiet"]);
    assert_eq!(hash(&bob, &before, "HEAD"), hash(&alice, &repo, "main"));
}

#[test]
fn a_fresh_clone_has_pushed_branches_and_tags() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    alice.git(&repo, &["switch", "--quiet", "side"]);
    commit(&alice, &repo, "on side");
    alice.git_cleanly(&repo, &["tag", "--annotate", "v3", "--message=third"]);
    alice.git(&repo, &["push", "--quiet", "origin", "side"]);
    alice.git(&repo, &["push", "--quiet", "origin", "v2", "v3"]);
    // One that has nothing new in it.
    alice.git(&repo, &["push", "--quiet", "origin", "main:same"]);

    let bob = Node::without_identity(&network);
    let copy = clone(&bob, &url, "copy");
    assert!(official(&bob).starts_with("number 4, "));
    for (theirs, ours) in [
        ("origin/main", "main"),
        ("origin/side", "side"),
        ("origin/same", "main"),
        ("v1", "v1"),
        ("v2", "v2"),
        ("v3", "v3"),
    ] {
        assert_eq!(
            hash(&bob, &copy, theirs),
            hash(&alice, &repo, ours),
            "{ours}"
        );
    }
    // Which branch is the default one doesn't change.
    let current = bob.git(&copy, &["branch", "--show-current"]);
    assert_eq!(current, "main\n");
    assert_eq!(bob.git(&copy, &["tag"]), "v1\nv2\nv3\n");
}

#[test]
fn only_a_maintainer_can_push() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let listed = alice.git(&repo, &["ls-remote", "origin"]);
    let reason = "error: you aren't a maintainer of this repo";
    for node in [Node::new(&network), Node::without_identity(&network)] {
        let copy = clone(&node, &url, "copy");
        commit(&node, &copy, "not official");
        for push in [
            &["origin", "main"][..],
            &["--force", "origin", "main"],
            &["origin", "main:new"],
            &["origin", "main:refs/tags/new"],
            &["origin", "--delete", "v1"],
        ] {
            assert_refused(&node, &copy, push, reason);
        }
        assert_eq!(node.git(&copy, &["ls-remote", "origin"]), listed);
        assert_ne!(
            hash(&node, &copy, "origin/main"),
            hash(&node, &copy, "main")
        );
    }
    assert_eq!(alice.git(&repo, &["ls-remote", "origin"]), listed);
    assert!(official(&alice).starts_with("number 1, "));

    // The advice for sharing a version of their own works.
    let carol = Node::new(&network);
    let copy = clone(&carol, &url, "copy");
    commit(&carol, &copy, "carol's");
    carol.git(&copy, &["remote", "remove", "origin"]);
    let own = carol.share(&copy, &[]);
    assert_ne!(common::url(&own), url);
}

#[test]
fn dropping_official_commits_needs_force() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    commit(&alice, &repo, "dropped");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let dropped = hash(&alice, &repo, "main");
    alice.git(&repo, &["reset", "--quiet", "--hard", "main~1"]);
    commit(&alice, &repo, "instead");
    let push = ["origin", "main"];
    assert_refused(&alice, &repo, &push, "(non-fast-forward)");
    // Tags don't move without it either.
    alice.git(&repo, &["tag", "--force", "v1", "main"]);
    assert_refused(&alice, &repo, &["origin", "v1"], "(already exists)");

    alice.git(
        &repo,
        &["push", "--quiet", "--force", "origin", "main", "v1"],
    );
    let bob = Node::without_identity(&network);
    let copy = clone(&bob, &url, "copy");
    let main = hash(&alice, &repo, "main");
    assert_ne!(main, dropped);
    assert_eq!(hash(&bob, &copy, "origin/main"), main);
    assert_eq!(hash(&bob, &copy, "v1"), main);

    // The maintainer's other clone doesn't know about this yet.
    let other = clone(&alice, &url, "other");
    commit(&alice, &repo, "newest");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    commit(&alice, &other, "behind");
    assert_refused(&alice, &other, &push, "(fetch first)");
    alice.git(&other, &["push", "--quiet", "--force", "origin", "main"]);
    let forced = hash(&alice, &other, "main");
    let listed = || bob.git(&copy, &["ls-remote", "origin", "main"]);
    assert_eq!(listed(), format!("{forced}\trefs/heads/main\n"));

    // A lease allows it too, but only for what this clone has seen.
    let lease = ["--force-with-lease", "origin", "main"];
    assert_refused(&alice, &repo, &lease, "(stale info)");
    alice.git(&repo, &["fetch", "--quiet"]);
    alice.git(
        &repo,
        &["push", "--quiet", "--force-with-lease", "origin", "main"],
    );
    let main = hash(&alice, &repo, "main");
    assert_eq!(listed(), format!("{main}\trefs/heads/main\n"));

    assert_refused(&alice, &other, &push, "main -> main (");
    alice.git(&other, &["pull", "--quiet", "--rebase", "-Xtheirs"]);
    alice.git(&other, &["push", "--quiet", "origin", "main"]);
    let pushed = hash(&alice, &other, "main");
    assert_eq!(listed(), format!("{pushed}\trefs/heads/main\n"));

    // It can still add a branch without knowing all of main's history.
    alice.git(
        &repo,
        &["push", "--quiet", "origin", "main~1:refs/heads/old"],
    );
    clone(&bob, &url, "again");
}

#[test]
fn any_branch_but_the_default_one_can_be_deleted() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    alice.git(&repo, &["push", "--quiet", "origin", "side", "v2"]);
    let bob = Node::without_identity(&network);
    let list = || bob.git(bob.home.path(), &["ls-remote", &url]);
    assert!(list().contains("refs/heads/side"));

    let reason = "a clone checks this branch out, so it can't be deleted";
    assert_refused(&alice, &repo, &["origin", "--delete", "main"], reason);
    // It doesn't matter which one is checked out here.
    alice.git(&repo, &["switch", "--quiet", "side"]);
    assert_refused(&alice, &repo, &["origin", "--delete", "main"], reason);
    let force = ["--force", "origin", ":main"];
    assert_refused(&alice, &repo, &force, reason);

    alice.git(&repo, &["push", "--quiet", "origin", "--delete", "side"]);
    alice.git(&repo, &["push", "--quiet", "origin", "--delete", "v2"]);
    let main = hash(&alice, &repo, "main");
    let expected = format!("{main}\tHEAD\n{main}\trefs/heads/main\n{main}\trefs/tags/v1\n");
    assert_eq!(list(), expected);
    let copy = clone(&bob, &url, "copy");
    let head = "  origin/HEAD -> origin/main\n  origin/main\n";
    assert_eq!(bob.git(&copy, &["branch", "--remotes"]), head);

    // What was deleted can come back.
    alice.git(&repo, &["push", "--quiet", "origin", "side"]);
    let copy = clone(&bob, &url, "again");
    assert_eq!(
        hash(&bob, &copy, "origin/side"),
        hash(&alice, &repo, "side")
    );

    // A clone that hasn't seen the newest commits can delete and add branches too.
    let other = clone(&alice, &url, "other");
    alice.git(&repo, &["switch", "--quiet", "main"]);
    commit(&alice, &repo, "newest");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    commit(&alice, &other, "elsewhere");
    let both = ["push", "--quiet", "origin", ":side", "HEAD:refs/heads/new"];
    alice.git(&other, &both);
    let copy = clone(&bob, &url, "newest");
    assert_eq!(
        hash(&bob, &copy, "origin/new"),
        hash(&alice, &other, "HEAD")
    );
    assert_eq!(
        hash(&bob, &copy, "origin/main"),
        hash(&alice, &repo, "main")
    );
    assert!(!bob.git(&copy, &["branch", "--remotes"]).contains("side"));
}

#[test]
fn what_nobody_could_clone_is_refused_and_the_rest_is_published() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    alice.git(&repo, &["notes", "add", "--message=note"]);
    let notes = ["origin", "refs/notes/commits"];
    let reason = "(only branches and tags can be published)";
    assert_refused(&alice, &repo, &notes, reason);
    // Git can't have a branch in a folder with the name of another branch.
    let nested = ["origin", "side:refs/heads/main/x"];
    assert_refused(&alice, &repo, &nested, "together with refs/heads/main");
    let atomic = ["--atomic", "origin", "side", "refs/notes/commits"];
    assert_refused(&alice, &repo, &atomic, "--atomic was used");

    let both = ["push", "origin", "side", "refs/notes/commits"];
    let (ok, _, error) = alice.try_git(&repo, &both);
    assert!(!ok);
    assert!(error.contains("side -> side"), "{error}");
    let bob = Node::without_identity(&network);
    let copy = clone(&bob, &url, "copy");
    assert_eq!(
        hash(&bob, &copy, "origin/side"),
        hash(&alice, &repo, "side")
    );
    assert!(official(&bob).starts_with("number 2, "));
}

#[test]
fn a_push_without_changes_publishes_nothing() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    let (ok, _, error) = alice.try_git(&repo, &["push", "origin", "main"]);
    assert!(ok, "{error}");
    assert_eq!(error, "Everything up-to-date\n");

    commit(&alice, &repo, "new");
    let (ok, _, error) = alice.try_git(&repo, &["push", "--dry-run", "origin", "main"]);
    assert!(ok, "{error}");
    assert!(!error.contains("Published"), "{error}");
    assert!(official(&alice).starts_with("number 1, "));
    // Only what is needed is stored: the pack from `init` and its manifest.
    let id = fs::read_dir(alice.data_dir().join("repos")).unwrap();
    let packs = id.map(|repo| repo.unwrap().path().join("packs")).next();
    let packs = || fs::read_dir(packs.clone().unwrap()).unwrap().count();
    assert_eq!(packs(), 2);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    assert_eq!(packs(), 4);
    alice.git(&repo, &["push", "--quiet", "origin", "main:same"]);
    assert_eq!(packs(), 4);
}

#[test]
fn pushes_at_the_same_time_dont_undo_each_other() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let names = ["a", "b", "c", "d", "e"];
    let copies = names.map(|name| {
        let copy = clone(&alice, &url, name);
        commit(&alice, &copy, name);
        copy
    });
    let results: Vec<_> = std::thread::scope(|scope| {
        let alice = &alice;
        let pushes = names.iter().zip(&copies).map(|(name, copy)| {
            let to = format!("HEAD:refs/heads/{name}");
            scope.spawn(move || alice.try_git(copy, &["push", "origin", &to]))
        });
        let pushes: Vec<_> = pushes.collect();
        pushes
            .into_iter()
            .map(|push| push.join().unwrap())
            .collect()
    });
    // Whoever succeeded is official, and the others know that they aren't.
    let listed = alice.git(&repo, &["ls-remote", "origin"]);
    let mut published = 0;
    for ((name, copy), (ok, _, error)) in names.iter().zip(&copies).zip(results) {
        let line = format!("{}\trefs/heads/{name}\n", hash(&alice, copy, "HEAD"));
        assert_eq!(listed.contains(&line), ok, "{listed}{error}");
        if ok {
            published += 1;
        } else {
            assert!(error.contains("Run git fetch, then push again"), "{error}");
        }
    }
    assert!(published > 0);
    let number = format!("number {}, ", published + 1);
    assert!(official(&alice).starts_with(&number));
    clone(&Node::without_identity(&network), &url, "copy");
}

#[test]
fn repos_with_sha256_hashes_can_be_pushed_to() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = alice.repo_with("repo", &["init", "--object-format=sha256"]);
    let output = alice.share(&repo, &[]);
    commit(&alice, &repo, "new");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let copy = clone(&bob, url(&output), "copy");
    assert_eq!(hash(&bob, &copy, "HEAD"), hash(&alice, &repo, "main"));
}
