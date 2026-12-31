//! Checks `gittorrent unseed` with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use common::{Network, Node, url};

const NOW_SHARES: &str = "This computer now shares the repo too";
const REMAIN: &str = "Copies that others have remain";
const RISK: &str = "Warning: nobody else is known to have the newest state of this repo: ";
const UNCHANGED: &str = "error: the answer wasn't 'yes', so nothing was changed";

fn id(url: &str) -> &str {
    &url["gittorrent://".len()..][..64]
}

/// Runs `gittorrent unseed` with this input. Returns whether it succeeded, then what it
/// printed to stdout and stderr.
fn unseed(node: &Node, id: &str, input: &str) -> (bool, String, String) {
    let file = node.home.path().join("input");
    fs::write(&file, input).unwrap();
    let mut command = node.command("gittorrent", node.home.path());
    command
        .args(["unseed", id])
        .stdin(Stdio::from(fs::File::open(&file).unwrap()));
    let output = command.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.success(),
        text(output.stdout),
        text(output.stderr),
    )
}

/// Unseeds a repo that someone else has too, so there is no question.
#[track_caller]
fn unseed_safely(node: &Node, id: &str) -> String {
    let (ok, output, error) = unseed(node, id, "");
    assert!(ok, "{output}{error}");
    assert!(output.contains(REMAIN), "{output}");
    assert!(!output.contains(RISK), "{output}");
    output
}

/// Checks that a node asks before it deletes a repo, for this reason, and keeps it.
#[track_caller]
fn assert_asks(node: &Node, id: &str, reason: &str) {
    for answer in ["", "no\n"] {
        let (ok, output, error) = unseed(node, id, answer);
        assert!(!ok, "{output}");
        assert!(output.contains(&format!("{RISK}{reason}")), "{output}");
        assert!(!output.contains(REMAIN), "{output}");
        assert!(error.contains(UNCHANGED), "{error}");
        assert!(lists(node, id));
    }
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    node.home.path().join(folder)
}

#[track_caller]
fn assert_cant_clone(node: &Node, url: &str) {
    let (ok, _, error) = node.try_git(node.home.path(), &["clone", url, "failed"]);
    assert!(!ok);
    assert!(error.contains("error: couldn't reach anyone"), "{error}");
}

fn push(node: &Node, repo: &Path, message: &str) {
    node.git(repo, &["commit", "--allow-empty", "--message", message]);
    node.git(repo, &["push", "--quiet", "origin", "main"]);
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// Whether anything in `gittorrent status` mentions the repo.
fn lists(node: &Node, id: &str) -> bool {
    node.status(&["--verbose"]).contains(id)
}

/// Starts the daemon, and waits until it serves every repo.
fn start(node: &Node) {
    let mut daemon = node.start_daemon();
    while !node.status(&[]).starts_with("Daemon: running") {
        assert!(daemon.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(10));
    }
    thread::spawn(move || daemon.wait());
}

/// Where a node shares the repo with this ID.
#[track_caller]
fn url_on(node: &Node, id: &str) -> String {
    let status = node.status(&[]);
    let mut urls = status.lines().filter_map(|l| l.strip_prefix("  URL: "));
    let url = urls.find(|url| url.contains(id));
    url.expect(&status).to_owned()
}

/// Commits a file of 2 MB that doesn't compress.
fn add_noise(node: &Node, repo: &Path) {
    let mut number = 1u64;
    let noise = std::iter::repeat_with(|| {
        number ^= number << 13;
        number ^= number >> 7;
        number ^= number << 17;
        number.to_be_bytes()[0]
    });
    fs::write(
        repo.join("noise"),
        noise.take(2_000_000).collect::<Vec<_>>(),
    )
    .unwrap();
    node.git(repo, &["add", "noise"]);
    node.git(repo, &["commit", "--quiet", "--message=noise"]);
}

/// The size of the data folder in KB, as `du -sh` counts it.
fn disk_usage(node: &Node) -> u32 {
    let mut du = node.command("du", node.home.path());
    let output = du.arg("-sk").arg(node.data_dir()).output().unwrap().stdout;
    let output = String::from_utf8(output).unwrap();
    output.split_whitespace().next().unwrap().parse().unwrap()
}

/// Which files in the data folder have this text in their name or contents.
fn files_with(node: &Node, text: &str) -> String {
    let find = "find . -name \"*$0*\"; grep -rlsF -D skip \"$0\" .";
    let mut command = node.command("sh", &node.data_dir());
    let output = command.args(["-c", find, text]).output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// Everything about a git repo that unseeding could change.
fn snapshot(node: &Node, repo: &Path) -> Vec<String> {
    node.git(repo, &["fsck", "--full", "--strict"]);
    let mut all = Vec::new();
    for args in [
        &["for-each-ref"][..],
        &["status", "--porcelain"],
        &["config", "--local", "--list"],
        &["stash", "list"],
        &["ls-files", "--stage"],
    ] {
        all.push(node.git(repo, args));
    }
    all
}

/// Alice with a shared repo, and its URL.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    add_noise(&alice, &repo);
    let url = url(&alice.share(&repo, &[])).to_owned();
    (alice, repo, url)
}

fn reader(network: &Network) -> Node {
    Node::without_identity(network)
}

#[test]
fn an_unseeded_repo_is_gone_even_after_a_restart_and_nothing_else_is() {
    let network = Network::new();
    let (alice, _, url) = shared(&network);
    let other = alice.repo("other");
    let other = common::url(&alice.share(&other, &[])).to_owned();
    let (bob, carol) = (reader(&network), reader(&network));
    let copy = clone(&bob, &url, "copy");
    let other_copy = clone(&bob, &other, "other");
    fs::write(copy.join("draft"), "not committed").unwrap();
    let copies = [&copy, &other_copy];
    let before = copies.map(|copy| snapshot(&bob, copy));
    let [at_bob, other_at_bob] = [&url, &other].map(|url| url_on(&bob, id(url)));
    clone(&carol, &at_bob, "before");
    // Otherwise, she could get it from her own node later.
    unseed_safely(&carol, id(&url));

    let size = disk_usage(&bob);
    let output = unseed_safely(&bob, id(&url));
    let freed = size - disk_usage(&bob);
    assert!(freed > 1900, "{freed}");
    // Bob can get it again from those who have it, but never at this address.
    assert!(
        output.contains(&format!("others instead: {url}\n")),
        "{output}"
    );
    assert!(!output.contains(&at_bob), "{output}");

    for _ in 0..2 {
        assert!(!lists(&bob, id(&url)));
        assert_eq!(files_with(&bob, id(&url)), "");
        assert_ne!(files_with(&bob, id(&other)), "");
        assert_cant_clone(&carol, &at_bob);
        assert_eq!(url_on(&bob, id(&other)), other_at_bob);
        assert!(
            carol
                .git(carol.home.path(), &["ls-remote", &other_at_bob])
                .contains("main")
        );
        assert_eq!(copies.map(|copy| snapshot(&bob, copy)), before);
        // Only the other repo is left.
        assert_eq!(bob.stored_repos(), 1);
        bob.stop_daemon();
        start(&bob);
    }
    // Others aren't affected.
    clone(&carol, &url, "from-alice");
}

#[test]
fn only_a_clone_fetch_or_push_brings_a_repo_back() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let mut bob = reader(&network);
    // So often that syncs and unseeding get in each other's way.
    bob.sync = Some(5);
    let copy = clone(&bob, &url, "copy");
    let mut addresses = vec![url_on(&bob, id(&url))];
    let again = |addresses: &mut Vec<String>| {
        let new = url_on(&bob, id(&url));
        assert!(!addresses.contains(&new), "{new}");
        clone(&reader(&network), &new, "copy");
        addresses.push(new);
    };

    for folder in ["one", "two", "three"] {
        unseed_safely(&bob, id(&url));
        // Neither time nor looking at it is enough.
        bob.git(&copy, &["ls-remote", "origin"]);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(bob.stored_repos(), 0);
        clone(&bob, &url, folder);
        again(&mut addresses);

        unseed_safely(&bob, id(&url));
        let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
        assert!(ok, "{error}");
        assert!(error.contains(NOW_SHARES), "{error}");
        again(&mut addresses);
    }

    // Alice's own URL has only the address that is gone.
    let output = unseed_safely(&alice, id(&url));
    let (_, advice) = output.split_once("before you fetch or push: git ").unwrap();
    let advice = advice.trim().replace('\'', "");
    alice.git(&repo, &advice.split(' ').collect::<Vec<_>>());
    assert_eq!(alice.stored_repos(), 0);
    push(&alice, &repo, "again");
    let carol = reader(&network);
    bob.stop_daemon();
    let copy = clone(&carol, &url_on(&alice, id(&url)), "copy");
    assert_eq!(hash(&carol, &copy, "HEAD"), hash(&alice, &repo, "main"));
}

#[test]
fn it_asks_first_unless_someone_has_the_newest_state() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let id = id(&url);
    assert_asks(
        &alice,
        id,
        "this node doesn't know anyone else who shares it.",
    );

    // Alice's node hears of bob's when it gives him the push. Then he misses one.
    let bob = reader(&network);
    let copy = clone(&bob, &url, "copy");
    let at_bob = url_on(&bob, id);
    let with_bob = format!("{url}&{}", at_bob.split_once('?').unwrap().1);
    alice.git(&repo, &["remote", "set-url", "origin", &with_bob]);
    push(&alice, &repo, "second");
    bob.stop_daemon();
    push(&alice, &repo, "third");
    assert_asks(&alice, id, "couldn't reach anyone who shares this repo.");
    start(&bob);
    let older = "everyone who answered has only the older official state number 2, but this node has number 3.";
    assert_asks(&alice, id, older);
    clone(&reader(&network), &url, "copy");

    // Those who are behind can go without a question, and so can alice once bob has it.
    unseed_safely(&bob, id);
    bob.git(&copy, &["fetch", "--quiet"]);
    let new = url_on(&bob, id);
    let with_bob = format!("{url}&{}", new.split_once('?').unwrap().1);
    alice.git(&repo, &["remote", "set-url", "origin", &with_bob]);
    push(&alice, &repo, "fourth");
    let output = unseed_safely(&alice, id);
    assert!(output.contains(&new), "{output}");
}

#[test]
fn the_last_copy_can_be_deleted_after_a_yes() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let before = snapshot(&alice, &repo);
    let command = format!("gittorrent unseed {}", id(&url));
    let prompt = "To delete it anyway, type yes: ";
    let (ok, shown) = alice.in_terminal(alice.home.path(), &command, &[(prompt, "yes")]);
    assert!(ok, "{shown}");
    assert!(shown.contains("Asking others whether they have"), "{shown}");
    assert!(shown.contains(RISK) && shown.contains(REMAIN), "{shown}");
    // There is nobody whose address could help.
    assert!(!shown.contains("gittorrent://"), "{shown}");
    assert!(!lists(&alice, id(&url)));
    assert_eq!(alice.stored_repos(), 0);
    assert_cant_clone(&reader(&network), &url);
    assert_eq!(snapshot(&alice, &repo), before);

    // Sharing it under a new ID still works.
    let (ok, _, error) = alice.init(&repo, &[]);
    assert!(!ok);
    assert!(error.contains("git remote remove origin"), "{error}");
    alice.git(&repo, &["remote", "remove", "origin"]);
    let new = common::url(&alice.share(&repo, &[])).to_owned();
    assert_ne!(id(&new), id(&url));
    clone(&reader(&network), &new, "copy");
}

#[test]
fn what_isnt_a_stored_repo_is_refused() {
    let network = Network::new();
    let (alice, _, url) = shared(&network);
    let unknown = "ab".repeat(32);
    for (wrong, reason) in [
        ("repo", "'repo' isn't a repo ID"),
        (&url, "isn't a repo ID"),
        (&id(&url)[1..], "isn't a repo ID"),
        (&unknown, "this node doesn't have the repo ab"),
    ] {
        let (ok, output, error) = unseed(&alice, wrong, "yes\n");
        assert!(!ok, "{output}");
        assert_eq!(output, "");
        assert!(error.contains(reason), "{error}");
        assert!(error.contains("run: gittorrent status"), "{error}");
    }
    assert!(lists(&alice, id(&url)));
}

#[test]
fn a_damaged_repo_can_be_unseeded() {
    let network = Network::new();
    let (_alice, _, url) = shared(&network);
    let bob = reader(&network);
    clone(&bob, &url, "copy");
    let stored = bob.data_dir().join("repos").join(id(&url));
    fs::write(stored.join("state"), "wrong").unwrap();
    bob.stop_daemon();
    assert_asks(&bob, id(&url), &format!("{} is damaged", stored.display()));
    let (ok, _, error) = unseed(&bob, id(&url), "yes\n");
    assert!(ok, "{error}");
    assert_eq!(bob.stored_repos(), 0);
    let copy = clone(&bob, &url, "again");
    bob.git(&copy, &["fsck", "--full", "--strict"]);
}

#[test]
fn a_removal_that_a_crash_stopped_ends_at_the_next_start() {
    let network = Network::new();
    let (_alice, _, url) = shared(&network);
    let bob = reader(&network);
    clone(&bob, &url, "copy");
    let old = url_on(&bob, id(&url));
    bob.stop_daemon();
    let repos = bob.data_dir().join("repos");
    let removed = repos.join(format!("removed-{}", id(&url)));
    fs::rename(repos.join(id(&url)), &removed).unwrap();
    assert!(!lists(&bob, id(&url)));

    start(&bob);
    let start = Instant::now();
    while removed.exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(10));
    }
    clone(&bob, &url, "again");
    assert_ne!(url_on(&bob, id(&url)), old);
}
