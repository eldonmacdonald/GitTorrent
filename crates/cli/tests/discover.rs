//! Checks that nodes find each other without depending on one address, with real
//! daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::{Network, Node, url};
use gittorrent_core::url::RepoUrl;

/// In milliseconds. Nodes with this tell each other about new repos, but the next sync
/// is so far away that no test depends on one.
const HARDLY_EVER: u32 = 1_000_000;
const ELSEWHERE: &str = "Another computer has this update too now";
const ONLY_HERE: &str = "Only this computer has this update so far";

fn node(network: &Network) -> Node {
    let mut node = Node::without_identity(network);
    node.sync = Some(HARDLY_EVER);
    node
}

fn maintainer(network: &Network) -> Node {
    let node = node(network);
    node.create_identity();
    node.unlock();
    node
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    let copy = node.home.path().join(folder);
    node.git(&copy, &["fsck", "--full", "--strict"]);
    copy
}

/// Commits and pushes a new file. Returns what git said.
fn push(node: &Node, repo: &Path, file: &str) -> String {
    fs::write(repo.join(file), file).unwrap();
    node.git(repo, &["add", file]);
    node.git(repo, &["commit", "--quiet", "--message", file]);
    let (ok, _, error) = node.try_git(repo, &["push", "origin", "HEAD"]);
    assert!(ok, "{error}");
    error
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// Where a node shares the repo that is also at `url`.
fn address_on(node: &Node, url: &str) -> String {
    let (id, _) = url.split_once('?').unwrap();
    let status = node.status(&[]);
    let mut urls = status.lines().filter_map(|l| l.strip_prefix("  URL: "));
    let found = urls.find(|found| found.starts_with(id)).expect(&status);
    RepoUrl::parse(found).unwrap().peers[0].to_string()
}

/// The peers of the repo at `url` that a node lists.
fn peers(node: &Node, url: &str) -> Vec<String> {
    let (id, _) = url.split_once('?').unwrap();
    let id = id.strip_prefix("gittorrent://").unwrap();
    let status = node.status(&["--verbose"]);
    let (_, section) = status.split_once(&format!("Repo {id}\n")).expect(&status);
    let section = section.split("\n\n").next().unwrap();
    let peers = section.lines().filter_map(|line| {
        let (address, _) = line.strip_prefix("    ")?.split_once("  ")?;
        address.ends_with(".onion").then(|| address.to_owned())
    });
    peers.collect()
}

#[track_caller]
fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until `node` knows that `other` shares the repo too.
#[track_caller]
fn wait_for_peer(node: &Node, other: &Node, url: &str) {
    let address = address_on(other, url);
    wait_until("it knows the other node", || {
        peers(node, url).contains(&address)
    });
}

#[test]
fn a_node_finds_a_peer_that_isnt_in_its_url_and_can_fetch_from_it() {
    let network = Network::new();
    let (alice, bob, carol) = (maintainer(&network), node(&network), node(&network));
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let url = url(&shared);
    clone(&bob, url, "copy");
    wait_for_peer(&alice, &bob, url);

    let copy = clone(&carol, url, "copy");
    let (at_alice, at_bob) = (address_on(&alice, url), address_on(&bob, url));
    assert!(!url.contains(&at_bob));
    let known = peers(&carol, url);
    assert!(known.contains(&at_alice) && known.contains(&at_bob));
    // Carol tells the others about herself too.
    wait_for_peer(&alice, &carol, url);
    wait_for_peer(&bob, &carol, url);

    // Bob gets this one while carol is offline, and then alice is gone.
    carol.stop_daemon();
    let error = push(&alice, &repo, "new");
    assert!(error.contains(ELSEWHERE), "{error}");
    alice.stop_daemon();
    let (ok, _, error) = carol.try_git(&copy, &["fetch"]);
    assert!(ok, "{error}");
    assert!(error.contains("Downloaded "), "{error}");
    assert!(!error.contains("warning"), "{error}");
    let main = hash(&alice, &repo, "main");
    assert_eq!(hash(&carol, &copy, "origin/main"), main);
    // Her copy still names nobody but alice.
    let origin = carol.git(&copy, &["remote", "get-url", "origin"]);
    assert_eq!(origin.trim(), url);
    assert!(peers(&carol, url).contains(&at_bob));
}

#[test]
fn a_push_ends_once_another_computer_has_it() {
    let network = Network::new();
    let (alice, bob, carol) = (maintainer(&network), node(&network), node(&network));
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let url = url(&shared);
    // Nobody else is there yet.
    let error = push(&alice, &repo, "one");
    assert!(error.contains("Published the official state number 2."));
    assert!(error.contains(ONLY_HERE), "{error}");
    assert!(!error.contains(ELSEWHERE), "{error}");

    clone(&bob, url, "copy");
    wait_for_peer(&alice, &bob, url);
    let copy = clone(&carol, url, "copy");
    carol.stop_daemon();
    let error = push(&alice, &repo, "two");
    alice.stop_daemon();
    assert!(error.contains("Published the official state number 3."));
    assert!(error.contains(ELSEWHERE), "{error}");
    assert!(!error.contains(ONLY_HERE), "{error}");

    // Bob did nothing, and carol knew only of alice when she was last online.
    carol.git(&copy, &["pull", "--quiet"]);
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
    assert_eq!(fs::read(copy.join("two")).unwrap(), b"two");
    carol.git(&copy, &["fsck", "--full", "--strict"]);
    // Someone new can get it through bob, too.
    let dave = node(&network);
    let (id, _) = url.split_once('?').unwrap();
    let from_bob = format!("{id}?peer={}", address_on(&bob, url));
    let copy = clone(&dave, &from_bob, "copy");
    assert_eq!(hash(&dave, &copy, "HEAD"), hash(&alice, &repo, "main"));
}

#[test]
fn a_push_succeeds_and_says_so_if_every_peer_is_offline() {
    let network = Network::new();
    let (alice, bob) = (maintainer(&network), node(&network));
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let url = url(&shared);
    let copy = clone(&bob, url, "copy");
    wait_for_peer(&alice, &bob, url);
    bob.stop_daemon();
    let error = push(&alice, &repo, "one");
    assert!(error.contains("Published the official state number 2."));
    assert!(error.contains(ONLY_HERE), "{error}");
    bob.git(&copy, &["fetch", "--quiet"]);
    let main = hash(&alice, &repo, "main");
    assert_eq!(hash(&bob, &copy, "origin/main"), main);

    // With --quiet, git shows none of it, but others still get the update.
    fs::write(repo.join("two"), "two").unwrap();
    alice.git(&repo, &["add", "two"]);
    alice.git(&repo, &["commit", "--quiet", "--message=two"]);
    let (ok, _, error) = alice.try_git(&repo, &["push", "--quiet", "origin", "main"]);
    assert!(ok);
    assert_eq!(error, "");
    alice.stop_daemon();
    assert!(bob.status(&[]).contains("number 3, signed by "));
}

#[test]
fn nodes_know_each_other_after_a_restart() {
    let network = Network::new();
    let (alice, bob, carol) = (maintainer(&network), node(&network), node(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let url = url(&shared);
    clone(&bob, url, "copy");
    wait_for_peer(&alice, &bob, url);
    clone(&carol, url, "copy");
    wait_for_peer(&bob, &carol, url);
    wait_for_peer(&carol, &bob, url);
    let at_carol = address_on(&carol, url);
    let from_bob = |status: &str| status.contains(&at_carol);
    bob.stop_daemon();
    // Even while the daemon isn't running.
    assert!(from_bob(&bob.status(&["--verbose"])));
    let mut daemon = bob.start_daemon();
    wait_until("the daemon runs", || {
        bob.status(&[]).starts_with("Daemon: running")
    });
    assert!(peers(&bob, url).contains(&at_carol));
    bob.stop_daemon();
    daemon.wait().unwrap();
}

#[test]
fn a_peer_that_never_answered_yet_is_still_known_after_a_restart() {
    let network = Network::new();
    let (alice, bob, mut carol) = (maintainer(&network), node(&network), node(&network));
    // Carol's node only hears of bob's, and connects to nobody after the clone.
    carol.sync = None;
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let url = url(&shared);
    clone(&bob, url, "copy");
    wait_for_peer(&alice, &bob, url);
    let copy = clone(&carol, url, "copy");
    carol.stop_daemon();
    push(&alice, &repo, "new");
    alice.stop_daemon();
    carol.git(&copy, &["fetch", "--quiet"]);
    let main = hash(&alice, &repo, "main");
    assert_eq!(hash(&carol, &copy, "origin/main"), main);
}

#[test]
fn a_node_never_names_the_peers_of_another_repo() {
    let network = Network::new();
    let (alice, bob, carol) = (maintainer(&network), node(&network), node(&network));
    let (one, two) = (alice.repo("one"), alice.repo("two"));
    alice.git(&two, &["commit", "--allow-empty", "--message=only here"]);
    let shared = [&one, &two].map(|repo| url(&alice.share(repo, &[])).to_owned());
    clone(&bob, &shared[0], "one");
    clone(&bob, &shared[1], "two");
    for shared in &shared {
        wait_for_peer(&alice, &bob, shared);
    }
    clone(&carol, &shared[0], "one");
    let known = peers(&carol, &shared[0]);
    assert!(known.contains(&address_on(&bob, &shared[0])));
    for node in [&alice, &bob] {
        assert!(!known.contains(&address_on(node, &shared[1])));
    }
}

#[test]
fn an_old_computer_gets_what_is_pushed_from_a_new_one() {
    let network = Network::new();
    let (old, new) = (maintainer(&network), node(&network));
    let repo = old.repo("repo");
    let shared = old.share(&repo, &[]);
    let url = url(&shared);
    let backup = old.home.path().join("backup");
    let path = backup.to_str().unwrap();
    let (ok, _, error) = old.gittorrent(&["identity", "export", path], "");
    assert!(ok, "{error}");
    let input = format!("{}\n", common::PASSPHRASE);
    let (ok, _, error) = new.gittorrent(&["identity", "import", path], &input);
    assert!(ok, "{error}");
    new.unlock();

    let copy = clone(&new, url, "copy");
    let error = push(&new, &copy, "new");
    assert!(error.contains("at a new URL: "), "{error}");
    assert!(error.contains(ELSEWHERE), "{error}");
    new.stop_daemon();
    // Whoever has only the old URL gets it too.
    let listed = old.git(old.home.path(), &["ls-remote", url, "refs/heads/main"]);
    assert!(listed.starts_with(&hash(&new, &copy, "main")), "{listed}");
}
