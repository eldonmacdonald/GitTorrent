//! Checks that nodes get new official states by themselves, with real daemons, the
//! real `git` and no Tor.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::{Network, Node, url};

/// Short enough that tests don't take long, in milliseconds.
const OFTEN: u32 = 300;
const NOTHING_NEW: &str = "Downloaded nothing, because this repo already has everything.\n";
const ALREADY_HERE: &str = "Downloaded nothing, because this computer already has the repo.\n";
const NO_PEER: &str = "couldn't reach anyone who shares this repo";

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    let copy = node.home.path().join(folder);
    node.git(&copy, &["fsck", "--full", "--strict"]);
    copy
}

/// Commits and pushes a new file for each of these names.
fn push(node: &Node, repo: &Path, files: &[&str]) {
    for file in files {
        fs::write(repo.join(file), file).unwrap();
        node.git(repo, &["add", file]);
        node.git(repo, &["commit", "--quiet", "--message", file]);
    }
    node.git(repo, &["push", "--quiet", "origin", "HEAD"]);
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// What follows this in the only repo that `gittorrent status` shows.
#[track_caller]
fn field<'a>(status: &'a str, name: &str) -> &'a str {
    let mut lines = status.lines().filter_map(|line| {
        let (found, value) = line.strip_prefix("  ")?.split_once(':')?;
        (found == name).then(|| value.trim())
    });
    let value = lines.next().unwrap_or_else(|| panic!("{name}: {status}"));
    assert_eq!(lines.next(), None, "{status}");
    value
}

fn state_number(status: &str) -> &str {
    let state = field(status, "Official state").strip_prefix("number ");
    state.unwrap().split_once(',').unwrap().0
}

/// Runs nothing but `gittorrent status` on a node until it shows what is expected.
#[track_caller]
fn wait_until(node: &Node, is_expected: impl Fn(&str) -> bool) -> String {
    let start = Instant::now();
    loop {
        let status = node.status(&[]);
        if is_expected(&status) {
            return status;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Alice with a shared repo, its URL, and Bob with a clone of it, whose daemon
/// syncs often.
fn shared(network: &Network) -> (Node, PathBuf, String, Node, PathBuf) {
    let (alice, mut bob) = (Node::new(network), Node::without_identity(network));
    bob.sync = Some(OFTEN);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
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

#[test]
fn a_node_that_was_offline_gets_and_passes_on_what_it_missed() {
    let network = Network::new();
    let (alice, repo, _, bob, _) = shared(&network);
    bob.stop_daemon();
    push(&alice, &repo, &["one"]);
    push(&alice, &repo, &["two", "three"]);
    assert_eq!(state_number(&bob.status(&[])), "1");

    // Nobody runs a git command there.
    start_daemon(&bob);
    let status = wait_until(&bob, |status| state_number(status) == "3");
    alice.stop_daemon();
    let carol = Node::without_identity(&network);
    let copy = clone(&carol, field(&status, "URL"), "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
    assert_eq!(fs::read(copy.join("three")).unwrap(), b"three");
}

#[test]
fn a_sync_changes_nothing_in_the_users_repo() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    push(&alice, &repo, &["file"]);
    bob.git(&copy, &["pull", "--quiet"]);
    fs::write(copy.join("file"), "changed").unwrap();
    fs::write(copy.join("staged"), "staged").unwrap();
    fs::write(copy.join("untracked"), "untracked").unwrap();
    bob.git(&copy, &["add", "staged"]);

    let snapshot = || {
        let mut found = vec![copy.clone()];
        let mut files = Vec::new();
        while let Some(path) = found.pop() {
            if path.is_dir() {
                let entries = fs::read_dir(&path).unwrap();
                found.extend(entries.map(|entry| entry.unwrap().path()));
            } else {
                files.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
        files.sort();
        files
    };
    let show = || {
        let commands = [
            &["status"][..],
            &["diff"],
            &["diff", "--cached"],
            &["for-each-ref"],
        ];
        commands.map(|args| bob.git(&copy, args))
    };
    // This lets git update its index, which it does whenever it looks at files.
    let before = show();
    let files = snapshot();
    push(&alice, &repo, &["one"]);
    alice.git(&repo, &["push", "--quiet", "origin", "side", "v2"]);
    wait_until(&bob, |status| state_number(status) == "4");
    assert!(snapshot() == files);
    assert_eq!(show(), before);
}

#[test]
fn status_counts_new_commits_until_they_are_fetched() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    let commits = |number, commits: &str| {
        let status = wait_until(&bob, |status| state_number(status) == number);
        let found = field(&status, "New commits");
        assert_eq!(found.split('.').next().unwrap(), commits, "{status}");
    };
    commits("1", "none");
    push(&alice, &repo, &["one"]);
    commits("2", "1");
    push(&alice, &repo, &["two", "three"]);
    commits("3", "3");
    // A new name for old commits, then a branch with one more commit.
    alice.git(&repo, &["push", "--quiet", "origin", "main:same"]);
    commits("4", "3");
    alice.git(&repo, &["push", "--quiet", "origin", "side"]);
    commits("5", "4");
    // The daemon isn't needed for this.
    bob.stop_daemon();
    commits("5", "4");

    let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
    assert!(ok, "{error}");
    assert!(error.contains(ALREADY_HERE), "{error}");
    commits("5", "none");
    let fetched = bob.git(&copy, &["rev-list", "--count", "main..origin/main"]);
    assert_eq!(fetched, "3\n");

    // Commits that were replaced aren't among those to fetch.
    push(&alice, &repo, &["four"]);
    commits("6", "1");
    alice.git(&repo, &["commit", "--quiet", "--amend", "--message=better"]);
    alice.git(&repo, &["push", "--quiet", "--force", "origin", "main"]);
    commits("7", "1");
    bob.git(&copy, &["fetch", "--quiet"]);
    commits("7", "none");
}

#[test]
fn status_shows_when_the_last_and_next_sync_are_and_why_one_failed() {
    let network = Network::new();
    let (alice, mut bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    // Whole seconds are shown.
    bob.sync = Some(2_000);
    clone(&bob, &url, "copy");
    let status = bob.status(&[]);
    assert_eq!(field(&status, "Last sync"), "none since the daemon started");
    let next = field(&status, "Next sync").to_owned();
    assert!(next.starts_with("20") && next.ends_with(" UTC"), "{next}");

    let time = |text: &str| {
        let text = text.replace(' ', "T").replace("TUTC", "Z");
        humantime::parse_rfc3339(&text).expect(&text)
    };
    let has_both = |status: &str| {
        field(status, "Last sync").starts_with("20") && field(status, "Next sync").starts_with("20")
    };
    let status = wait_until(&bob, has_both);
    let (last, after) = (field(&status, "Last sync"), field(&status, "Next sync"));
    assert!(time(last) >= time(&next), "{next}\n{status}");
    let gap = time(after).duration_since(time(last)).unwrap().as_secs();
    assert!((1..=5).contains(&gap), "{status}");

    alice.stop_daemon();
    let status = wait_until(&bob, |status| field(status, "Last sync").contains("failed"));
    let (_, reason) = field(&status, "Last sync")
        .split_once(" UTC, failed: ")
        .unwrap();
    assert!(reason.starts_with(NO_PEER), "{status}");
    assert_eq!(state_number(&status), "1");
    start_daemon(&alice);
    push_after_restart(&alice, &repo);
    // Alice may already have given it to bob before his next sync.
    wait_until(&bob, |status| {
        state_number(status) == "2" && !status.contains("failed")
    });

    // Alice has nobody to ask.
    let status = alice.status(&[]);
    let expected = "not needed, because this node publishes the repo";
    assert_eq!(field(&status, "Last sync"), expected);
}

fn push_after_restart(node: &Node, repo: &Path) {
    node.unlock();
    push(node, repo, &["new"]);
}

#[test]
fn what_is_synced_can_be_fetched_when_no_peer_is_reachable() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network);
    let other = bob.home.path().join("other");
    bob.git(bob.home.path(), &["clone", "--quiet", "copy", "other"]);
    let origin = bob.git(&copy, &["remote", "get-url", "origin"]);
    bob.git(&other, &["remote", "set-url", "origin", origin.trim()]);
    push(&alice, &repo, &["one"]);
    wait_until(&bob, |status| state_number(status) == "2");
    let main = hash(&alice, &repo, "main");
    alice.stop_daemon();

    // Only a fetch may use what can be out of date.
    let (ok, listed, error) = bob.try_git(&copy, &["ls-remote", "origin"]);
    assert!(!ok && listed.is_empty(), "{listed}");
    assert!(error.contains(&format!("error: {NO_PEER}")), "{error}");

    for (copy, command) in [(&copy, "fetch"), (&other, "pull")] {
        let (ok, _, error) = bob.try_git(copy, &[command]);
        assert!(ok, "{error}");
        assert!(error.contains("warning: this gets only what"), "{error}");
        assert!(error.contains(NO_PEER), "{error}");
        assert!(error.contains(ALREADY_HERE), "{error}");
        assert_eq!(hash(&bob, copy, "origin/main"), main);
        bob.git(copy, &["fsck", "--full", "--strict"]);
    }
    assert_eq!(hash(&bob, &other, "main"), main);
    assert_eq!(field(&bob.status(&[]), "New commits"), "none");

    // Now there is nothing left to fetch, so this is an error again.
    for copy in [&copy, &other] {
        let (ok, _, error) = bob.try_git(copy, &["fetch"]);
        assert!(!ok);
        assert!(error.contains(&format!("error: {NO_PEER}")), "{error}");
        assert!(!error.contains("Downloaded"), "{error}");
    }

    start_daemon(&alice);
    let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
    assert!(ok, "{error}");
    assert_eq!(error, NOTHING_NEW);
}

#[test]
fn a_damaged_download_is_refused_and_tried_again() {
    let network = Network::new();
    let (alice, repo, _, bob, _) = shared(&network);
    bob.stop_daemon();
    push(&alice, &repo, &["one"]);
    push(&alice, &repo, &["two"]);
    let repos = fs::read_dir(alice.data_dir().join("repos")).unwrap();
    let folder = repos.map(|repo| repo.unwrap().path()).next().unwrap();
    let packs = fs::read_dir(folder.join("packs")).unwrap();
    let packs = packs.map(|file| file.unwrap().path());
    let packs = packs.filter(|file| file.extension().unwrap() == "pack");
    let newest = packs.max_by_key(|file| fs::metadata(file).unwrap().modified().unwrap());
    let newest = newest.unwrap();
    let good = fs::read(&newest).unwrap();
    let mut bad = good.clone();
    bad[20] ^= 1;
    fs::write(&newest, bad).unwrap();

    start_daemon(&bob);
    let status = wait_until(&bob, |status| field(status, "Last sync").contains("failed"));
    assert!(
        field(&status, "Last sync").contains("a chunk doesn't match its manifest"),
        "{status}"
    );
    assert_eq!(state_number(&status), "1");
    fs::write(&newest, good).unwrap();
    wait_until(&bob, |status| state_number(status) == "3");
    // No temporary file is left.
    let left = fs::read_dir(bob.data_dir()).unwrap();
    let mut left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    left.sort();
    assert_eq!(left, ["daemon", "git", "repos"]);
}

#[test]
fn every_repo_syncs_at_its_own_times() {
    let network = Network::new();
    let (alice, mut bob) = (Node::new(&network), Node::without_identity(&network));
    bob.sync = Some(1_000_000);
    for name in ["one", "two", "three", "four"] {
        let shared = alice.share(&alice.repo(name), &[]);
        clone(&bob, url(&shared), name);
    }
    let next = || {
        let status = bob.status(&[]);
        let times = status.lines().filter(|line| line.contains("Next sync:"));
        let mut times: Vec<_> = times.map(str::to_owned).collect();
        assert_eq!(times.len(), 4, "{status}");
        times.sort();
        times.dedup();
        times
    };
    // Two of them could be in the same second by chance.
    let before = next();
    assert!(before.len() > 2, "{before:?}");
    bob.stop_daemon();
    start_daemon(&bob);
    let after = next();
    assert!(after.len() > 2, "{after:?}");
    assert_ne!(after, before);
}

/// The circuits that `gittorrent status --verbose` lists under a repo.
fn circuits<'a>(status: &'a str, url: &str) -> Vec<&'a str> {
    let id = &url["gittorrent://".len()..][..64];
    let start = status.find(&format!("Repo {id}\n")).expect(status);
    let section = status[start..].split("\n\n").next().unwrap();
    let lines = section.lines().filter(|line| line.contains(", opened 20"));
    lines
        .map(|line| line.split_whitespace().next().unwrap())
        .collect()
}

#[test]
fn repos_that_sync_share_no_circuit() {
    let network = Network::new();
    let founders = [Node::new(&network), Node::new(&network)];
    let mut bob = Node::without_identity(&network);
    bob.sync = Some(OFTEN);
    let urls = [0, 1].map(|index| {
        let founder: &Node = &founders[index];
        let url = url(&founder.share(&founder.repo("repo"), &[])).to_owned();
        clone(&bob, &url, &format!("copy{index}"));
        url
    });

    // A clone uses two circuits, and each sync one more.
    let start = Instant::now();
    let status = loop {
        let status = bob.status(&["--verbose"]);
        if urls.iter().all(|url| circuits(&status, url).len() >= 6) {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        thread::sleep(Duration::from_millis(20));
    };
    let [first, second] = urls.each_ref().map(|url| circuits(&status, url));
    assert!(!first.iter().any(|id| second.contains(id)), "{status}");
    assert!(!status.contains("failed"), "{status}");
}
