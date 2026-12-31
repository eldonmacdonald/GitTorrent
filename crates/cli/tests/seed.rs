//! Checks that nodes share what they cloned, with real daemons, the real `git` and
//! no Tor.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use common::{Network, Node, url};

const NOW_SHARES: &str = "This computer now shares the repo too";

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    let copy = node.home.path().join(folder);
    node.git(&copy, &["fsck", "--full", "--strict"]);
    copy
}

fn push(node: &Node, repo: &Path, message: &str) {
    node.git(repo, &["commit", "--allow-empty", "--message", message]);
    node.git(repo, &["push", "--quiet", "origin", "main"]);
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// What follows this in the only repo of `gittorrent status`.
#[track_caller]
fn from_status(node: &Node, start: &str) -> String {
    let status = node.status(&[]);
    let mut found = status.lines().filter_map(|line| line.strip_prefix(start));
    let line = found.next().expect(&status).to_owned();
    assert_eq!(found.next(), None, "{status}");
    line
}

fn status_url(node: &Node) -> String {
    from_status(node, "  URL: ")
}

/// The number of the state that a node has and gives to others.
fn state_number(node: &Node) -> u64 {
    let state = from_status(node, "  Official state:  number ");
    state.split_once(',').unwrap().0.parse().unwrap()
}

/// Alice with a shared repo that consists of two packs, and its URL.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    push(&alice, &repo, "pushed");
    (alice, repo, url)
}

fn reader(network: &Network) -> Node {
    Node::without_identity(network)
}

#[test]
fn a_clone_stays_available_after_the_founder_left() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let main = hash(&alice, &repo, "main");
    let bob = reader(&network);
    clone(&bob, &url, "copy");
    alice.stop_daemon();

    // Everyone who has it can pass it on, also after a restart and without the
    // clone itself.
    let mut last = bob;
    for _ in 0..2 {
        let next = reader(&network);
        fs::remove_dir_all(last.home.path().join("copy")).unwrap();
        let from = status_url(&last);
        assert_ne!(from, url);
        last.stop_daemon();
        let mut daemon = last.start_daemon();
        // It answers commands only once it serves every repo.
        while !last.status(&[]).starts_with("Daemon: running") {
            assert!(daemon.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(10));
        }
        let copy = clone(&next, &from, "copy");
        assert_eq!(hash(&next, &copy, "HEAD"), main);
        assert_eq!(hash(&next, &copy, "v1"), hash(&alice, &repo, "v1"));
        assert_eq!(state_number(&next), 2);
        last.stop_daemon();
        daemon.wait().unwrap();
        last = next;
    }
}

#[test]
fn a_node_shares_its_clone_after_the_terminal_was_closed() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = reader(&network);
    // The terminal ends along with the command, and git started the daemon in it.
    let command = format!("git clone '{url}' copy");
    let (ok, shown) = bob.in_terminal(bob.home.path(), &command, &[]);
    assert!(ok, "{shown}");
    assert!(shown.contains(NOW_SHARES), "{shown}");
    // Everything was in the clone's own download.
    assert!(!shown.contains("Getting the rest"), "{shown}");
    assert_eq!(bob.daemons().len(), 1);

    alice.stop_daemon();
    let carol = reader(&network);
    let copy = clone(&carol, &status_url(&bob), "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
}

#[test]
fn a_fetch_updates_what_the_node_shares() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = reader(&network);
    let copy = clone(&bob, &url, "copy");
    let shared = status_url(&bob);
    push(&alice, &repo, "one");
    push(&alice, &repo, "two");
    alice.git(&repo, &["push", "--quiet", "origin", "side"]);
    // Only looking at it changes nothing.
    bob.git(&copy, &["ls-remote", "origin"]);
    assert_eq!(state_number(&bob), 2);
    bob.git(&copy, &["fetch"]);
    assert_eq!(state_number(&bob), 5);

    // Here, git has nothing to ask for.
    alice.git(&repo, &["push", "--quiet", "origin", "--delete", "side"]);
    bob.git(&copy, &["fetch"]);
    assert_eq!(state_number(&bob), 6);

    alice.stop_daemon();
    let carol = reader(&network);
    let copy = clone(&carol, &shared, "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
    let branches = carol.git(&copy, &["branch", "--remotes"]);
    assert!(!branches.contains("side"), "{branches}");
}

#[test]
fn a_peer_that_is_behind_takes_nothing_back() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let (bob, carol) = (reader(&network), reader(&network));
    clone(&bob, &url, "copy");
    push(&alice, &repo, "newer");
    let copy = clone(&carol, &url, "copy");
    let main = hash(&alice, &repo, "main");

    let old = status_url(&bob);
    carol.git(&copy, &["remote", "set-url", "origin", &old]);
    carol.git(&copy, &["fetch"]);
    assert_eq!(state_number(&carol), 3);
    let listed = carol.git(&copy, &["ls-remote", "origin", "main"]);
    assert_eq!(listed, format!("{main}\trefs/heads/main\n"));
}

#[test]
fn a_node_needs_nobody_else_for_its_own_url() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = reader(&network);
    clone(&bob, &url, "copy");
    let own = status_url(&bob);
    alice.stop_daemon();
    network.take_down();
    let again = clone(&bob, &own, "again");
    assert_eq!(hash(&bob, &again, "HEAD"), hash(&alice, &repo, "main"));
    bob.git(&again, &["fetch"]);

    // It still knows whom it can ask for something newer.
    let (_, founder) = url.split_once("?peer=").unwrap();
    let status = bob.status(&["--verbose"]);
    let known = format!("    {founder}  not connected now");
    assert!(status.contains(&known), "{status}");
    assert!(status.contains("Recent problems: none"), "{status}");
}

#[test]
fn a_fetch_brings_back_what_the_node_lost() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = reader(&network);
    let copy = clone(&bob, &url, "copy");
    for is_new in [false, true] {
        bob.stop_daemon();
        fs::remove_dir_all(bob.data_dir().join("repos")).unwrap();
        if is_new {
            push(&alice, &repo, "new");
        }
        let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
        assert!(ok, "{error}");
        assert!(error.contains(NOW_SHARES), "{error}");
        assert_eq!(state_number(&bob), if is_new { 3 } else { 2 });
    }
    alice.stop_daemon();
    let carol = reader(&network);
    let copy = clone(&carol, &status_url(&bob), "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
}

/// Commits a file with noise, and pushes it.
fn push_noise(node: &Node, repo: &Path, seed: u64, length: usize) {
    write_noise(node, repo, seed, length);
    push(node, repo, &format!("noise{seed}"));
}

/// Stages a file that doesn't compress, which differs for each seed.
fn write_noise(node: &Node, repo: &Path, seed: u64, length: usize) {
    let mut number = seed;
    let noise = std::iter::repeat_with(|| {
        number ^= number << 13;
        number ^= number >> 7;
        number ^= number << 17;
        number.to_be_bytes()[0]
    });
    let name = format!("noise{seed}");
    fs::write(repo.join(&name), noise.take(length).collect::<Vec<_>>()).unwrap();
    node.git(repo, &["add", &name]);
}

/// Which files in a folder have these endings, by their number on the drive.
fn inodes(folder: &Path, ending: &str) -> BTreeSet<u64> {
    let files = fs::read_dir(folder)
        .unwrap()
        .map(|file| file.unwrap().path());
    let files = files.filter(|file| file.extension().is_some_and(|found| found == ending));
    files
        .map(|file| fs::metadata(file).unwrap().ino())
        .collect()
}

/// The folders where a clone and the node's only repo have their packs.
fn pack_folders(node: &Node, copy: &Path) -> (PathBuf, PathBuf) {
    let repos = fs::read_dir(node.data_dir().join("repos")).unwrap();
    let stored = repos.map(|repo| repo.unwrap().path()).next().unwrap();
    (copy.join(".git/objects/pack"), stored.join("packs"))
}

/// How many packs a clone and its node have in common.
fn shared_packs(node: &Node, copy: &Path) -> usize {
    let (gits, stored) = pack_folders(node, copy);
    let shared = inodes(&gits, "pack")
        .intersection(&inodes(&stored, "pack"))
        .count();
    // Only those are kept.
    assert_eq!(inodes(&gits, "keep").len(), shared);
    let names = fs::read_dir(gits)
        .unwrap()
        .map(|file| file.unwrap().file_name());
    assert!(
        !names
            .into_iter()
            .any(|name| name.to_str().unwrap().starts_with("tmp"))
    );
    shared
}

#[test]
fn large_packs_are_on_the_disk_once_and_either_side_can_be_deleted() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    push_noise(&alice, &repo, 1, 2_000_000);
    let bob = reader(&network);
    let copies = ["one", "two"].map(|folder| clone(&bob, &url, folder));
    for copy in &copies {
        assert_eq!(shared_packs(&bob, copy), 1);
        // Git doesn't write it again, and small ones are its own business.
        bob.git(copy, &["gc", "--quiet", "--prune=now"]);
        assert_eq!(shared_packs(&bob, copy), 1);
        bob.git(copy, &["fsck", "--full", "--strict"]);
    }
    push_noise(&alice, &repo, 2, 100_000);
    bob.git(&copies[0], &["fetch"]);
    assert_eq!(shared_packs(&bob, &copies[0]), 1);
    push_noise(&alice, &repo, 3, 2_000_000);
    bob.git(&copies[0], &["fetch"]);
    assert_eq!(shared_packs(&bob, &copies[0]), 2);
    bob.git(&copies[0], &["fetch", "--refetch"]);
    assert_eq!(shared_packs(&bob, &copies[0]), 2);

    let main = hash(&alice, &repo, "main");
    alice.stop_daemon();
    fs::remove_dir_all(&copies[0]).unwrap();
    let carol = reader(&network);
    let copy = clone(&carol, &status_url(&bob), "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), main);
    carol.stop_daemon();
    fs::remove_dir_all(carol.data_dir()).unwrap();
    carol.git(&copy, &["fsck", "--full", "--strict"]);
    assert!(fs::read(copy.join("noise3")).unwrap() == fs::read(repo.join("noise3")).unwrap());
}

/// How much space the files in these folders take up. Those that are the same file on
/// the drive count once.
fn size(folders: [&Path; 2]) -> u64 {
    let mut found = folders.map(Path::to_owned).to_vec();
    let (mut seen, mut size) = (BTreeSet::new(), 0);
    while let Some(path) = found.pop() {
        let metadata = fs::symlink_metadata(&path).unwrap();
        if metadata.is_dir() {
            let entries = fs::read_dir(&path).unwrap();
            found.extend(entries.map(|entry| entry.unwrap().path()));
        } else if seen.insert(metadata.ino()) {
            size += metadata.len();
        }
    }
    size
}

#[test]
fn what_is_published_is_on_the_publishers_disk_once_after_git_cleaned_up() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    let commit_noise = |repo: &Path, seed: u64| {
        write_noise(&alice, repo, seed, 2_000_000);
        let message = format!("--message={seed}");
        alice.git(repo, &["commit", "--quiet", &message]);
    };
    commit_noise(&repo, 1);
    alice.git(&repo, &["switch", "--quiet", "--create", "private"]);
    commit_noise(&repo, 2);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    let private = hash(&alice, &repo, "private");
    let output = alice.share(&repo, &[]);
    let hint = "To free that space, run: git gc";
    assert!(output.contains(hint), "{output}");
    assert_eq!(shared_packs(&alice, &repo), 1);
    let total = |repo: &Path| size([&repo.join(".git"), &alice.data_dir()]);
    assert!(total(&repo) > 5_900_000);
    let clean_up = |repo: &Path, shared| {
        alice.git(repo, &["gc", "--quiet"]);
        assert_eq!(shared_packs(&alice, repo), shared);
        alice.git(repo, &["fsck", "--full", "--strict"]);
    };
    clean_up(&repo, 1);
    assert!((4_000_000..4_200_000).contains(&total(&repo)));
    assert_eq!(hash(&alice, &repo, "private"), private);

    // A clone pushes, as other maintainers do. A small push isn't linked, and neither
    // is one that git has to complete, because it only changes part of a file.
    let copy = clone(&alice, url(&output), "copy");
    push_noise(&alice, &copy, 3, 2_000_000);
    assert_eq!(shared_packs(&alice, &copy), 2);
    push_noise(&alice, &copy, 4, 10_000);
    let mut changed = fs::read(copy.join("noise3")).unwrap();
    changed[1_000_000] ^= 1;
    fs::write(copy.join("noise3"), changed).unwrap();
    write_noise(&alice, &copy, 5, 1_500_000);
    alice.git(&copy, &["add", "noise3"]);
    push(&alice, &copy, "changed");
    clean_up(&copy, 2);

    // Everyone still gets the same.
    let bob = reader(&network);
    let theirs = clone(&bob, url(&output), "copy");
    assert_eq!(hash(&bob, &theirs, "HEAD"), hash(&alice, &copy, "main"));
    // A small repo needs no advice.
    let output = alice.share(&alice.repo("small"), &[]);
    assert!(!output.contains(hint), "{output}");
}

#[test]
fn a_fetch_shares_what_a_sync_got_before() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let mut bob = reader(&network);
    bob.sync = Some(300);
    let copy = clone(&bob, &url, "copy");
    push_noise(&alice, &repo, 1, 2_000_000);
    let start = std::time::Instant::now();
    while state_number(&bob) < 3 {
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(shared_packs(&bob, &copy), 0);
    bob.git(&copy, &["pull", "--quiet"]);
    assert_eq!(shared_packs(&bob, &copy), 1);
    bob.git(&copy, &["fsck", "--full", "--strict"]);
    assert_eq!(hash(&bob, &copy, "HEAD"), hash(&alice, &repo, "main"));
}

#[test]
fn clones_at_the_same_time_are_shared_once() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = reader(&network);
    thread::scope(|scope| {
        for folder in ["a", "b", "c", "d"] {
            let (bob, url) = (&bob, &url);
            scope.spawn(move || clone(bob, url, folder));
        }
    });
    assert_eq!(bob.stored_repos(), 1);
    alice.stop_daemon();
    let carol = reader(&network);
    let copy = clone(&carol, &status_url(&bob), "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
}

#[test]
fn a_clone_that_cant_be_stored_still_works() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let bob = reader(&network);
    let repos = bob.data_dir().join("repos");
    fs::create_dir_all(&repos).unwrap();
    let allow = |mode| fs::set_permissions(&repos, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o500);
    let (ok, _, error) = bob.try_git(bob.home.path(), &["clone", &url, "copy"]);
    allow(0o700);
    assert!(ok, "{error}");
    let warning = "warning: others can't get this from this computer: can't save the repo in";
    assert!(error.contains(warning), "{error}");
    assert!(!error.contains(NOW_SHARES), "{error}");
    let copy = bob.home.path().join("copy");
    assert_eq!(hash(&bob, &copy, "HEAD"), hash(&alice, &repo, "main"));
    assert_eq!(bob.stored_repos(), 0);
}

#[test]
fn a_clone_that_fails_isnt_shared() {
    let network = Network::new();
    let (alice, _, url) = shared(&network);
    let id = &url["gittorrent://".len()..][..64];
    let packs = alice.data_dir().join("repos").join(id).join("packs");
    for file in fs::read_dir(packs).unwrap() {
        let file = file.unwrap().path();
        if file.extension().unwrap() == "pack" {
            let mut contents = fs::read(&file).unwrap();
            contents[20] ^= 1;
            fs::write(&file, contents).unwrap();
        }
    }
    let bob = reader(&network);
    let (ok, ..) = bob.try_git(bob.home.path(), &["clone", &url, "copy"]);
    assert!(!ok);
    assert_eq!(bob.stored_repos(), 0);
    // Not even a temporary file is left, only the daemon's and the git settings.
    let left = fs::read_dir(bob.data_dir()).unwrap();
    let mut left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    left.sort();
    assert_eq!(left, ["daemon", "git"]);
}
