//! Fetches updates between nodes with real daemons, the real `git` and no Tor.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use common::{Network, Node, url};

const NOTHING_NEW: &str = "Downloaded nothing, because this repo already has everything.\n";
const ALREADY_HERE: &str = "Downloaded nothing, because this computer already has the repo.\n";

/// Bytes that don't compress, and differ for each seed.
fn noise(seed: u64, length: usize) -> Vec<u8> {
    let mut number = seed;
    let next = || {
        number ^= number << 13;
        number ^= number >> 7;
        number ^= number << 17;
        number.to_be_bytes()[0]
    };
    std::iter::repeat_with(next).take(length).collect()
}

fn commit(node: &Node, repo: &Path, file: &str, contents: &[u8]) {
    fs::write(repo.join(file), contents).unwrap();
    node.git(repo, &["add", file]);
    node.git(repo, &["commit", "--quiet", "--message", file]);
}

/// Commits a file of 100 kB that doesn't compress, and pushes it.
fn push_noise(node: &Node, repo: &Path, seed: u64) {
    commit(node, repo, &format!("noise{seed}"), &noise(seed, 100_000));
    node.git(repo, &["push", "--quiet", "origin", "HEAD"]);
}

/// Alice with a shared repo that has the branch `main` and a file of 300 kB, the
/// repo's URL, and Bob with a clone of it.
fn shared(network: &Network) -> (Node, PathBuf, String, Node, PathBuf) {
    let (alice, bob) = (Node::new(network), Node::without_identity(network));
    let repo = alice.repo("repo");
    commit(&alice, &repo, "first", &noise(1000, 300_000));
    let url = url(&alice.share(&repo, &[])).to_owned();
    let copy = clone(&bob, &url, "copy");
    (alice, repo, url, bob, copy)
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    node.home.path().join(folder)
}

/// Runs git, which must succeed, and returns what it printed to stderr.
#[track_caller]
fn messages(node: &Node, repo: &Path, args: &[&str]) -> String {
    let (ok, _, error) = node.try_git(repo, args);
    assert!(ok, "{args:?}: {error}");
    error
}

/// Runs a git command that has to download something. Returns how many bytes the
/// summary shows.
#[track_caller]
fn downloaded(node: &Node, repo: &Path, args: &[&str]) -> f64 {
    let error = messages(node, repo, args);
    let mut lines = error.lines();
    let summary = lines.find_map(|line| line.strip_prefix("Downloaded "));
    let summary = summary.unwrap_or_else(|| panic!("{error}"));
    let words: Vec<_> = summary.split(' ').collect();
    let [size, unit, "from", "1", "peer."] = words[..] else {
        panic!("{summary}")
    };
    let unit = match unit {
        "byte" | "bytes" => 1.0,
        "kB" => 1_000.0,
        "MB" => 1_000_000.0,
        _ => panic!("{summary}"),
    };
    size.parse::<f64>().unwrap() * unit
}

/// Checks that `origin/*` and the tags are at the hashes that `git ls-remote
/// origin` prints, and that nothing is missing or damaged.
#[track_caller]
fn assert_up_to_date(node: &Node, repo: &Path) {
    let listed = node.git(repo, &["ls-remote", "origin"]);
    let parse = |list: &str, space: char| -> BTreeMap<String, String> {
        let lines = list.lines().map(|line| line.split_once(space).unwrap());
        let refs = lines.filter(|(_, name)| !name.ends_with("HEAD") && !name.ends_with("^{}"));
        refs.map(|(hash, name)| (name.replace("/remotes/origin/", "/heads/"), hash.to_owned()))
            .collect()
    };
    let format = "--format=%(objectname) %(refname)";
    let ours = node.git(
        repo,
        &["for-each-ref", format, "refs/remotes/origin", "refs/tags"],
    );
    assert_eq!(parse(&ours, ' '), parse(&listed, '\t'));
    node.git(repo, &["fsck", "--full", "--strict"]);
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// Makes git delete everything that no branch or tag needs.
fn delete_unused(node: &Node, repo: &Path) {
    node.git(repo, &["reflog", "expire", "--expire=now", "--all"]);
    node.git(repo, &["gc", "--quiet", "--prune=now"]);
}

/// The path and contents of every file in a folder.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(self::files(&path));
        } else {
            let contents = fs::read(&path).unwrap();
            files.insert(path, contents);
        }
    }
    files
}

#[test]
fn a_fetch_updates_every_remote_branch_and_a_pull_also_the_current_one() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    let before = hash(&bob, &copy, "main");

    commit(&alice, &repo, "file", b"new");
    alice.git_cleanly(&repo, &["tag", "--annotate", "v3", "--message=third"]);
    let push = ["push", "--quiet", "origin", "main", "side", "v2", "v3"];
    alice.git(&repo, &push);
    bob.git(&copy, &["fetch"]);
    assert_up_to_date(&bob, &copy);
    let pushed = hash(&alice, &repo, "main");
    assert_eq!(hash(&bob, &copy, "origin/main"), pushed);
    let side = hash(&alice, &repo, "side");
    assert_eq!(hash(&bob, &copy, "origin/side"), side);
    // Only a pull changes the user's own branch and files.
    assert_eq!(hash(&bob, &copy, "main"), before);
    assert!(!copy.join("file").exists());
    bob.git(&copy, &["pull"]);
    assert_eq!(hash(&bob, &copy, "main"), pushed);
    assert_eq!(fs::read(copy.join("file")).unwrap(), b"new");

    // A pull does it all at once, also after a restart.
    commit(&alice, &repo, "file", b"newer");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    bob.stop_daemon();
    bob.git(&copy, &["pull"]);
    assert_up_to_date(&bob, &copy);
    assert_eq!(hash(&bob, &copy, "main"), hash(&alice, &repo, "main"));
    assert_eq!(fs::read(copy.join("file")).unwrap(), b"newer");
    assert_eq!(bob.git(&copy, &["status", "--porcelain"]), "");

    // Commits that were replaced, and a branch that was deleted.
    alice.git(&repo, &["commit", "--quiet", "--amend", "--message=better"]);
    alice.git(&repo, &["push", "--quiet", "--force", "origin", "main"]);
    alice.git(&repo, &["push", "--quiet", "origin", "--delete", "side"]);
    bob.git(&copy, &["fetch", "--prune"]);
    assert_up_to_date(&bob, &copy);
    let replaced = hash(&alice, &repo, "main");
    assert_eq!(hash(&bob, &copy, "origin/main"), replaced);
}

#[test]
fn a_small_change_to_a_large_repo_is_a_small_download() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = alice.repo("repo");
    for seed in 1..5 {
        let contents = noise(seed, 5_000_000);
        fs::write(repo.join(format!("large{seed}")), contents).unwrap();
    }
    alice.git(&repo, &["add", "."]);
    alice.git(&repo, &["commit", "--quiet", "--message=large"]);
    let output = alice.share(&repo, &[]);
    let args = ["clone", url(&output), "copy"];
    let whole = downloaded(&bob, bob.home.path(), &args);
    assert!((20e6..21e6).contains(&whole), "{whole}");
    let copy = bob.home.path().join("copy");

    // One change adds a file, and the other is in the middle of a large one.
    commit(&alice, &repo, "small", b"small");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let size = downloaded(&bob, &copy, &["fetch"]);
    assert!(size < 1_000.0, "{size}");
    let mut large = fs::read(repo.join("large1")).unwrap();
    large[2_500_000] ^= 1;
    commit(&alice, &repo, "large1", &large);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let size = downloaded(&bob, &copy, &["pull"]);
    assert!(size < 1_000_000.0, "{size}");
    assert_up_to_date(&bob, &copy);
    assert!(fs::read(copy.join("large1")).unwrap() == large);
}

#[test]
fn every_clone_downloads_only_what_it_doesnt_have() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    let is_one_push = |size: f64| (100e3..110e3).contains(&size);
    push_noise(&alice, &repo, 1);
    let newer = clone(&bob, &url, "newer");
    push_noise(&alice, &repo, 2);

    // Bob's node has the first push, but only one of his clones does.
    let size = downloaded(&bob, &copy, &["fetch"]);
    assert!(is_one_push(size), "{size}");
    // By now it has both.
    let error = messages(&bob, &newer, &["fetch"]);
    assert!(error.contains(ALREADY_HERE), "{error}");
    for copy in [&copy, &newer] {
        assert_up_to_date(&bob, copy);
    }

    // A worktree shares what the repo has.
    push_noise(&alice, &repo, 3);
    bob.git(&copy, &["worktree", "add", "--quiet", "../tree", "v1"]);
    let size = downloaded(&bob, &bob.home.path().join("tree"), &["fetch"]);
    assert!(is_one_push(size), "{size}");
    assert_eq!(messages(&bob, &copy, &["fetch"]), NOTHING_NEW);

    // This asks for everything on purpose, but the node still has it.
    let error = messages(&bob, &copy, &["fetch", "--refetch"]);
    assert!(error.contains(ALREADY_HERE), "{error}");
    for copy in [&copy, &newer] {
        bob.git(copy, &["fetch", "--quiet"]);
        assert_up_to_date(&bob, copy);
    }
}

#[test]
fn a_fetch_without_anything_new_says_so() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    // Git says nothing itself, or that every branch is up to date.
    for args in [
        &["fetch"][..],
        &["fetch", "origin"],
        &["fetch", "--all"],
        &["fetch", "--no-tags"],
        &["remote", "update"],
        &["pull"],
    ] {
        assert_eq!(messages(&bob, &copy, args), NOTHING_NEW, "{args:?}");
    }
    for args in [["fetch", "origin", "main"], ["pull", "origin", "main"]] {
        let error = messages(&bob, &copy, &args);
        assert!(error.ends_with(NOTHING_NEW), "{args:?}: {error}");
        assert_eq!(error.matches("Downloaded").count(), 1, "{error}");
    }
    let from_folder = ["-C", copy.to_str().unwrap(), "fetch"];
    let error = messages(&bob, bob.home.path(), &from_folder);
    assert_eq!(error, NOTHING_NEW);

    for args in [
        &["fetch", "--quiet"][..],
        &["pull", "--quiet"],
        // These never download anything.
        &["ls-remote", "origin"],
        &["remote", "show", "origin"],
    ] {
        assert_eq!(messages(&bob, &copy, args), "", "{args:?}");
    }
    // This has failed, whatever the repo has.
    let (ok, _, error) = bob.try_git(&copy, &["fetch", "origin", "missing"]);
    assert!(!ok);
    assert!(!error.contains("Downloaded"), "{error}");

    // A new name for an old commit isn't a download.
    alice.git(&repo, &["push", "--quiet", "origin", "main:same"]);
    let error = messages(&bob, &copy, &["fetch"]);
    assert!(error.contains("[new branch]"), "{error}");
    assert!(error.ends_with(NOTHING_NEW), "{error}");
    assert_up_to_date(&bob, &copy);
}

#[test]
fn a_fetch_that_reaches_nobody_changes_nothing() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    push_noise(&alice, &repo, 1);
    // Some work that isn't finished.
    fs::write(copy.join("first"), "changed").unwrap();
    fs::write(copy.join("staged"), "staged").unwrap();
    bob.git(&copy, &["add", "staged"]);
    let snapshot = || {
        let mut files = files(&copy);
        // Git empties this one before it contacts any remote, whatever its kind.
        files.remove(&copy.join(".git/FETCH_HEAD"));
        files
    };

    let before = snapshot();
    let assert_fails = |reason: &str| {
        for command in ["fetch", "pull"] {
            let (ok, output, error) = bob.try_git(&copy, &[command]);
            assert!(!ok);
            assert_eq!(output, "", "{command}");
            let reason = format!("error: {reason}");
            assert!(error.starts_with(&reason), "{command}: {error}");
            assert!(!error.contains("Downloaded"), "{command}: {error}");
            assert!(snapshot() == before, "{command}");
        }
    };
    alice.stop_daemon();
    assert_fails("couldn't reach anyone who shares this repo");
    network.take_down();
    assert_fails("can't connect to the test network");

    // It works again as soon as someone can be reached.
    network.bring_back();
    let mut daemon = alice.start_daemon();
    let size = downloaded(&bob, &copy, &["fetch"]);
    assert!((100e3..110e3).contains(&size), "{size}");
    assert_up_to_date(&bob, &copy);
    assert_eq!(fs::read(copy.join("first")).unwrap(), b"changed");
    alice.stop_daemon();
    daemon.wait().unwrap();
}

/// The files with the packs that a node stores, from the oldest to the newest.
fn stored_packs(node: &Node) -> Vec<PathBuf> {
    let repos = fs::read_dir(node.data_dir().join("repos")).unwrap();
    let repo = repos.map(|repo| repo.unwrap().path()).next().unwrap();
    let packs = fs::read_dir(repo.join("packs")).unwrap();
    let mut packs: Vec<_> = packs.map(|file| file.unwrap().path()).collect();
    packs.retain(|file| file.extension().is_some_and(|found| found == "pack"));
    packs.sort_by_key(|file| fs::metadata(file).unwrap().modified().unwrap());
    packs
}

#[test]
fn a_fetch_that_fails_partway_changes_no_branch_and_can_be_repeated() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    push_noise(&alice, &repo, 1);
    push_noise(&alice, &repo, 2);
    let newest = stored_packs(&alice).pop().unwrap();
    let good = fs::read(&newest).unwrap();
    let mut bad = good.clone();
    bad[50_000] ^= 1;
    fs::write(&newest, bad).unwrap();

    let refs = || bob.git(&copy, &["for-each-ref"]);
    let before = refs();
    let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
    assert!(!ok);
    let reason = "error: couldn't get this repo from a peer: a chunk doesn't match";
    assert!(error.contains(reason), "{error}");
    assert_eq!(refs(), before);

    fs::write(&newest, good).unwrap();
    bob.git(&copy, &["fetch"]);
    assert_up_to_date(&bob, &copy);
}

#[test]
fn what_git_has_deleted_since_comes_back() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network);
    let push = |args: &[&str]| alice.git(&repo, &[&["push", "--quiet", "origin"], args].concat());
    alice.git(&repo, &["switch", "--quiet", "side"]);
    push_noise(&alice, &repo, 1);
    bob.git(&copy, &["fetch"]);
    push(&["--delete", "side"]);
    let error = messages(&bob, &copy, &["fetch", "--prune"]);
    assert!(error.contains("[deleted]"), "{error}");
    assert!(error.ends_with(NOTHING_NEW), "{error}");
    let side = hash(&alice, &repo, "side");
    delete_unused(&bob, &copy);
    let (has_it, _, _) = bob.try_git(&copy, &["cat-file", "-e", &side]);
    assert!(!has_it);

    // The same commits come back, with another one on top. Bob's node still has
    // everything but that one.
    push(&["side"]);
    push_noise(&alice, &repo, 2);
    let size = downloaded(&bob, &copy, &["fetch"]);
    assert!((100e3..110e3).contains(&size), "{size}");
    assert_up_to_date(&bob, &copy);
    // A new clone gets each pack once.
    let carol = Node::without_identity(&network);
    let size = downloaded(&carol, carol.home.path(), &["clone", &url, "copy"]);
    assert!((500e3..515e3).contains(&size), "{size}");
    assert_up_to_date(&carol, &carol.home.path().join("copy"));

    // Here, git has deleted what the next commit builds on.
    bob.git(&copy, &["update-ref", "-d", "refs/remotes/origin/side"]);
    delete_unused(&bob, &copy);
    push_noise(&alice, &repo, 3);
    bob.git(&copy, &["fetch"]);
    assert_up_to_date(&bob, &copy);
}

#[test]
fn a_clone_of_only_one_branch_can_be_updated() {
    let network = Network::new();
    let (alice, repo, url, bob, _) = shared(&network);
    alice.git(&repo, &["switch", "--quiet", "side"]);
    push_noise(&alice, &repo, 1);
    let args = ["clone", "--quiet", "--single-branch", &url, "single"];
    bob.git(bob.home.path(), &args);
    let single = bob.home.path().join("single");
    delete_unused(&bob, &single);

    alice.git(&repo, &["switch", "--quiet", "main"]);
    for seed in [2, 3] {
        push_noise(&alice, &repo, seed);
        bob.git(&single, &["pull"]);
        assert_eq!(hash(&bob, &single, "main"), hash(&alice, &repo, "main"));
        bob.git(&single, &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn the_founders_other_clone_can_be_updated_without_a_download() {
    let network = Network::new();
    let (alice, repo, url, _, _) = shared(&network);
    let other = clone(&alice, &url, "other");
    network.take_down();
    push_noise(&alice, &other, 1);
    // This is the repo that `init` ran in, so it never fetched before.
    let error = messages(&alice, &repo, &["pull", "origin", "main"]);
    assert!(error.contains("Downloaded nothing"), "{error}");
    let pushed = hash(&alice, &other, "main");
    assert_eq!(hash(&alice, &repo, "origin/main"), pushed);
    assert_eq!(hash(&alice, &repo, "main"), pushed);
    alice.git(&repo, &["fsck", "--full", "--strict"]);
}

#[test]
fn repos_with_sha256_hashes_can_be_updated() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = alice.repo_with("repo", &["init", "--object-format=sha256"]);
    commit(&alice, &repo, "first", &noise(1000, 300_000));
    let copy = clone(&bob, url(&alice.share(&repo, &[])), "copy");
    push_noise(&alice, &repo, 1);
    let size = downloaded(&bob, &copy, &["pull"]);
    assert!((100e3..110e3).contains(&size), "{size}");
    assert_up_to_date(&bob, &copy);
}
