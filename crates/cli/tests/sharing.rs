//! Runs several nodes with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{Network, Node, url};

/// Runs `git ls-remote`, which must succeed, and returns what it lists.
fn list(node: &Node, url: &str) -> String {
    node.git(node.home.path(), &["ls-remote", url])
}

fn assert_cant_list(node: &Node, url: &str, reason: &str) {
    let (ok, output, error) = node.try_git(node.home.path(), &["ls-remote", url]);
    assert!(!ok, "{output}");
    assert_eq!(output, "");
    assert!(error.contains(&format!("error: {reason}")), "{error}");
}

/// What `git ls-remote` should print for a repo with these branches and tags.
fn listing(node: &Node, repo: &Path, names: &[&str]) -> String {
    names
        .iter()
        .map(|name| {
            let hash = node.git(repo, &["rev-parse", name]);
            format!("{}\t{name}\n", hash.trim())
        })
        .collect()
}

#[test]
fn another_node_lists_what_was_shared() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    let shared = listing(&alice, &repo, &["HEAD", "refs/heads/main", "refs/tags/v1"]);
    let output = alice.share(&repo, &[]);

    // Neither an identity nor a running daemon is needed.
    let bob = Node::without_identity(&network);
    assert_eq!(list(&bob, url(&output)), shared);
    assert_eq!(list(&alice, url(&output)), shared);
    assert_eq!(alice.git(&repo, &["ls-remote", "origin"]), shared);

    // Later changes aren't official until they are pushed.
    alice.git(&repo, &["commit", "--allow-empty", "--message=later"]);
    assert_eq!(list(&bob, url(&output)), shared);
}

#[test]
fn repos_with_sha256_hashes_work_too() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo_with("repo", &["init", "--object-format=sha256"]);
    let output = alice.share(&repo, &["--all"]);
    let names = [
        "HEAD",
        "refs/heads/main",
        "refs/heads/side",
        "refs/tags/v1",
        "refs/tags/v2",
    ];
    let bob = Node::without_identity(&network);
    assert_eq!(list(&bob, url(&output)), listing(&alice, &repo, &names));
}

#[test]
fn each_repo_has_its_own_address() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let (a, b) = (alice.repo("a"), alice.repo("b"));
    alice.git(&b, &["commit", "--allow-empty", "--message=only in b"]);
    let (a, b) = (alice.share(&a, &[]), alice.share(&b, &[]));
    let split = |output| {
        let (id, onion) = url(output).split_once("?peer=").unwrap();
        (id.to_owned(), onion.to_owned())
    };
    let ((id_a, onion_a), (id_b, onion_b)) = (split(&a), split(&b));
    assert_ne!(onion_a, onion_b);
    assert_ne!(list(&bob, url(&a)), list(&bob, url(&b)));

    // Nobody can find out that one node has both.
    let reason = "couldn't get this repo from a peer: it doesn't have this repo";
    assert_cant_list(&bob, &format!("{id_a}?peer={onion_b}"), reason);
    // The other peer in a URL can still have it.
    let both = format!("{id_b}?peer={onion_a}&peer={onion_b}");
    assert_eq!(list(&bob, &both), list(&bob, url(&b)));
}

#[test]
fn a_repo_can_be_reached_only_while_its_node_runs() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let repo = alice.repo("repo");
    let output = alice.share(&repo, &[]);
    let url = url(&output);
    let shared = list(&bob, url);

    alice.stop_daemon();
    assert_cant_list(&bob, url, "couldn't reach anyone who shares this repo");

    // The daemon serves every repo again, without being asked to.
    let mut daemon = alice.start_daemon();
    assert_eq!(list(&bob, url), shared);
    assert_eq!(common::url(&alice.share(&repo, &[])), url);
    alice.stop_daemon();
    daemon.wait().unwrap();
}

#[test]
fn incomplete_or_wrong_urls_are_refused_with_the_reason() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let output = alice.share(&alice.repo("repo"), &[]);
    let url = url(&output);
    let (bare, _) = url.split_once('?').unwrap();

    let last = &bare[bare.len() - 1..];
    let other = if last == "0" { "1" } else { "0" };
    let changed = url.replacen(&format!("{last}?"), &format!("{other}?"), 1);
    let reason = "couldn't get this repo from a peer: it doesn't have this repo";
    assert_cant_list(&bob, &changed, reason);

    assert_cant_list(&bob, bare, "the URL doesn't say where to find this repo");
    let incomplete = "this isn't a complete GitTorrent URL";
    assert_cant_list(&bob, &url[..url.len() - 1], incomplete);
    assert_cant_list(&bob, &format!("{bare}?peer=192.0.2.1"), incomplete);
    assert_cant_list(&bob, "gittorrent://abc", incomplete);
}

#[test]
fn says_when_the_network_is_down() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let output = alice.share(&alice.repo("repo"), &[]);
    network.take_down();
    assert_cant_list(&bob, url(&output), "can't connect to the test network");
}

#[test]
fn commands_at_the_same_time_share_one_daemon() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let output = alice.share(&alice.repo("repo"), &[]);
    let url = url(&output);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| list(&bob, url));
        }
    });
    assert_eq!(bob.daemons().len(), 1);

    // Another one would fight over the same files.
    let second = bob.start_daemon().wait_with_output().unwrap();
    assert!(second.status.success());
    assert_eq!(bob.daemons().len(), 1);
}

#[test]
fn only_the_owner_can_talk_to_the_daemon() {
    let node = Node::new(&Network::new());
    // Someone could have made the data folder themselves.
    fs::set_permissions(node.data_dir(), fs::Permissions::from_mode(0o755)).unwrap();
    node.share(&node.repo("repo"), &[]);
    let folder = fs::metadata(node.data_dir().join("daemon")).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);
}

#[test]
fn pushing_fails_clearly_for_now() {
    let alice = Node::new(&Network::new());
    let repo = alice.repo("repo");
    alice.share(&repo, &[]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    let (ok, _, error) = alice.try_git(&repo, &["push", "origin", "main"]);
    assert!(!ok);
    assert!(
        error.contains("publishing changes isn't possible yet"),
        "{error}"
    );
}
