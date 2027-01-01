//! Checks when patches and official updates are sent, and that nothing shows who made them,
//! between nodes with real daemons, the real `git` and no Tor.

mod common;
#[path = "common/peer.rs"]
mod peer;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use common::{
    NEW, NO_PATCHES, Network, Node, clone, commit, entry, files, list, send_now, start_daemon,
    stored, submit, submit_later, submitted, try_send, url, url_on, wait_until_stored,
};
use gittorrent_testpeer::misbehaviour::Misbehaviour;
use peer::{TestPeer, offered_at};

const FIRST_STATE: &str = "It offers the official state number 1.";
const NO_PATCH: &str = "It offers no patches.";
const AT_ONCE: &str = "Others can see when this was published, because changes to official branches and tags are sent at once.";

/// Alice with her shared repo, its URL, and Bob with a clone of it. Each of them sends
/// patches after this many milliseconds.
fn shared(network: &Network, patch: Option<u32>) -> (Node, PathBuf, String, Node, PathBuf) {
    let node = |nickname| {
        let mut node = Node::without_identity(network);
        node.patch = patch;
        node.create_identity_as(nickname);
        node.unlock();
        node
    };
    let (alice, bob) = (node("Alice"), node("Bob"));
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    let copy = clone(&bob, &url, "copy");
    (alice, repo, url, bob, copy)
}

/// Patches that wait on this node, and when each is due.
fn waiting(node: &Node) -> Vec<(String, SystemTime)> {
    let status = node.status(&[]);
    let lines = status.lines();
    let waiting = lines.filter_map(|line| line.strip_prefix("  Waiting patch:   "));
    let waiting = waiting.map(|line| {
        let (id, due) = line.split_once(", due ").expect(line);
        (id.to_owned(), time(due))
    });
    waiting.collect()
}

fn time(text: &str) -> SystemTime {
    let time = text.replace(' ', "T").replace("TUTC", "Z");
    humantime::parse_rfc3339(&time).expect(text)
}

/// Waits until `gittorrent status` contains this, or no longer does.
#[track_caller]
fn wait_for_status(node: &Node, text: &str, is_there: bool) {
    let start = Instant::now();
    loop {
        let status = node.status(&[]);
        if status.contains(text) == is_there {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Commits something on the current branch and pushes it there. Returns what this printed.
#[track_caller]
fn push(node: &Node, repo: &Path, contents: &str) -> String {
    commit(node, repo, contents);
    let (ok, output, error) = node.try_git(repo, &["push", "origin", "main"]);
    assert!(ok, "{output}{error}");
    error
}

/// A test peer that takes what it is offered, but tells nobody. `node` knows it.
fn keeper(network: &Network, node: &Node, repo: &Path, url: &str) -> TestPeer {
    let misbehaviour = Some(Misbehaviour::KeptOffers);
    let peer = TestPeer::join(network, &[node], url, misbehaviour).unwrap();
    introduce(node, repo, common::url(&peer.output()));
    peer
}

/// Lets a node know that the one at this URL shares the repo too.
fn introduce(node: &Node, repo: &Path, url: &str) {
    node.git(repo, &["fetch", "--quiet", url]);
    // It asks that one in the background.
    let (_, address) = url.split_once("?peer=").unwrap();
    let remembered = format!("    {address}  not connected now\n");
    let start = Instant::now();
    while !node.status(&["--verbose"]).contains(&remembered) {
        assert!(start.elapsed() < Duration::from_secs(20), "{address}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_push_says_when_a_patch_is_sent_and_others_see_it_only_then() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network, None);
    let carol = Node::without_identity(&network);
    let carols = clone(&carol, &url, "copy");
    commit(&bob, &copy, "new");
    let before = SystemTime::now();
    let (ok, _, error) = bob.try_git(&copy, &["push", "origin", NEW]);
    assert!(ok, "{error}");
    let id = submitted(&error).to_owned();

    // It says the same time in two ways, and how not to wait for it.
    let (_, rest) = error
        .split_once("It will be sent to others in about ")
        .unwrap();
    let (minutes, rest) = rest.split_once(" minutes, at ").expect(&error);
    let minutes: u64 = minutes.parse().unwrap();
    assert!((5..=60).contains(&minutes), "{error}");
    let (at, _) = rest.split_once(". ").unwrap();
    let wait = time(at).duration_since(before).unwrap();
    // The time is cut to whole seconds.
    assert!(
        (5 * 60 - 1..=60 * 60 + 10).contains(&wait.as_secs()),
        "{error}"
    );
    assert!(wait.as_secs().abs_diff(minutes * 60) <= 70, "{error}");
    let send = format!("\nTo send it now, run: gittorrent patch send {id}\n");
    assert!(error.contains(&send), "{error}");
    assert!(!error.contains("published"), "{error}");
    assert_eq!(waiting(&bob), [(id.clone(), time(at))]);

    // Nobody else gets it yet.
    let listed = format!("1 unmerged patch:\n\n{}", entry(&id, "new", &bob));
    for (node, dir) in [(&alice, &repo), (&carol, &carols)] {
        node.git(dir, &["fetch", "--quiet"]);
        node.git(dir, &["fetch", "--quiet", &url_on(&bob)]);
        assert_eq!(list(node, dir), NO_PATCHES);
    }
    assert_eq!(list(&bob, &copy), listed);

    send_now(&bob, &id);
    assert_eq!(waiting(&bob), []);
    assert_eq!(list(&bob, &copy), listed);
    for (node, dir) in [(&alice, &repo), (&carol, &carols)] {
        node.git(dir, &["fetch", "--quiet"]);
        wait_until_stored(node, 1);
        assert_eq!(list(node, dir), listed);
        assert_eq!(files(node), files(&bob));
    }

    // The times are random, and this says nothing if git shouldn't.
    let quiet = ["push", "--quiet", "origin", NEW];
    for _ in 0..4 {
        let (ok, _, error) = bob.try_git(&copy, &quiet);
        assert!(ok && error.is_empty(), "{error}");
    }
    let now = SystemTime::now();
    let waiting = waiting(&bob).into_iter().map(|(_, due)| due);
    let waits = waiting.map(|due| due.duration_since(now).unwrap().as_secs() / 10);
    let mut waits: Vec<_> = waits.collect();
    waits.sort_unstable();
    waits.dedup();
    assert!(waits.len() > 1, "{waits:?}");
    assert!(waits[0] >= 28 && waits[waits.len() - 1] <= 360, "{waits:?}");
    assert_eq!(stored(&alice), 1);
}

#[test]
fn a_patch_is_sent_by_itself_once_it_is_due() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network, Some(1500));
    commit(&bob, &copy, "new");
    let (ok, _, error) = bob.try_git(&copy, &["push", "origin", NEW]);
    assert!(ok, "{error}");
    let id = submitted(&error);
    let (_, due) = error.split_once("within a minute, at ").expect(&error);
    let due = time(due.split_once(". ").unwrap().0);
    // Nobody runs a command for it.
    wait_until_stored(&alice, 1);
    assert!(SystemTime::now() > due);
    assert!(list(&alice, &repo).contains(id));
    wait_for_status(&bob, "Waiting patch", false);
    let (ok, output, error) = try_send(&bob, id);
    assert!(ok, "{error}");
    assert!(output.contains("This patch isn't waiting"), "{output}");
}

#[test]
fn a_patch_is_sent_early_only_if_it_waits_and_someone_takes_it() {
    let network = Network::new();
    let (alice, _, _, bob, copy) = shared(&network, None);
    commit(&bob, &copy, "new");
    let id = submit_later(&bob, &copy);
    let assert_fails = |id: &str, reason: &str| {
        let (ok, output, error) = try_send(&bob, id);
        assert!(!ok && output.is_empty(), "{output}");
        assert!(error.starts_with("error: "), "{error}");
        assert!(error.contains(reason), "{error}");
    };
    assert_fails("new", "that isn't a patch ID");
    assert_fails(&id[1..], "run: gittorrent patch list");
    assert_fails(
        &"0".repeat(64),
        "this node doesn't have a patch with that ID",
    );
    assert_eq!(waiting(&bob).len(), 1);

    // Nobody is there. The next attempt is at another time, and the patch isn't lost.
    alice.stop_daemon();
    let before = waiting(&bob);
    assert_fails(
        &id,
        "nobody who shares this repo can be reached, so the patch is still waiting",
    );
    let now = SystemTime::now();
    let after = waiting(&bob);
    assert_ne!(after, before);
    let wait = after[0].1.duration_since(now).unwrap();
    assert!((4 * 60..=20 * 60).contains(&wait.as_secs()), "{wait:?}");
    let problem = format!(
        "couldn't send the patch {id} yet, because nobody who shares the repo could be reached"
    );
    wait_for_status(&bob, &problem, true);

    // This needs neither the passphrase nor the daemon from before.
    bob.stop_daemon();
    start_daemon(&alice);
    send_now(&bob, &id);
    assert_eq!(stored(&alice), 1);
    let (ok, output, _) = try_send(&bob, &id);
    assert!(
        ok && output.contains("another computer already has it"),
        "{output}"
    );
}

#[test]
fn a_push_to_an_official_branch_is_sent_at_once_and_says_so() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network, None);
    // Her node has to know someone.
    introduce(&alice, &repo, &url_on(&bob));
    let shown = push(&alice, &repo, "new");
    // Bob didn't ask for it.
    wait_for_status(&bob, "  Official state:  number 2, ", true);
    let published = format!("Published the official state number 2.\n{AT_ONCE}\n");
    assert!(shown.contains(&published), "{shown}");
    assert!(
        shown.contains("Another computer has this update too now"),
        "{shown}"
    );
    for of_patches in ["will be sent", "patch send", "minutes"] {
        assert!(!shown.contains(of_patches), "{of_patches}: {shown}");
    }
    // Then others can get it from her node too.
    assert!(!alice.status(&[]).contains("Offered state"));
    let second = "It offers the official state number 2.";
    assert_eq!(offered_at(&network, &alice, &url), [second, NO_PATCH]);

    // The same for a tag, but not if nothing was published or git should be quiet.
    alice.git(&repo, &["tag", "v3", "side"]);
    let dry_run = ["push", "--dry-run", "origin", "v3"];
    let quiet = ["push", "--quiet", "origin", "v3"];
    let (ok, _, error) = alice.try_git(&repo, &dry_run);
    assert!(ok && !error.contains(AT_ONCE), "{error}");
    let (ok, _, error) = alice.try_git(&repo, &["push", "origin", "v3"]);
    assert!(ok && error.contains(AT_ONCE), "{error}");
    alice.git(&repo, &["tag", "--force", "v3", "main"]);
    let (ok, _, error) = alice.try_git(&repo, &[&quiet[..], &["--force"]].concat());
    assert!(ok && error.is_empty(), "{error}");
    // A submission doesn't say it.
    commit(&bob, &copy, "patch");
    let (_, _, error) = bob.try_git(&copy, &["push", "origin", NEW]);
    assert!(!error.contains("Others can see"), "{error}");
}

#[test]
fn each_patch_and_push_has_its_own_circuit() {
    let network = Network::new();
    let (alice, repo, _, bob, copy) = shared(&network, None);
    introduce(&alice, &repo, &url_on(&bob));
    let mut purposes = Vec::new();
    for number in [2, 3] {
        push(&alice, &repo, &format!("number {number}"));
        purposes.push(format!(
            "giving others the official state number {number}, which was pushed here"
        ));
    }
    commit(&alice, &repo, "patch");
    for _ in 0..2 {
        let id = submit(&alice, &repo);
        purposes.push(format!(
            "giving others the patch {id}, which was submitted here"
        ));
    }
    wait_until_stored(&bob, 2);
    bob.git(&copy, &["fetch", "--quiet"]);

    let status = alice.status(&["--verbose"]);
    let (_, circuits) = status
        .split_once("Tor circuits in the last hour:\n")
        .unwrap();
    let circuits: Vec<_> = circuits
        .lines()
        .take_while(|line| line.starts_with("    "))
        .map(|line| line.trim().split_once("  ").unwrap())
        .collect();
    // Others are for answering bob, and for asking him.
    assert!(circuits.len() > purposes.len(), "{status}");
    for purpose in &purposes {
        let own = circuits
            .iter()
            .filter(|(_, used)| used.starts_with(purpose));
        let own: Vec<_> = own.map(|(id, _)| id).collect();
        assert!(!own.is_empty(), "{purpose}: {status}");
        for id in own {
            let uses = circuits.iter().filter(|(other, _)| other == id).count();
            assert_eq!(uses, 1, "{id}: {status}");
        }
    }
}

#[test]
fn what_others_receive_with_a_patch_or_push_doesnt_show_the_senders_address() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network, None);
    for (node, dir, what) in [(&bob, &copy, "patch"), (&alice, &repo, "push")] {
        // It joined through the other one, so it knows nothing of the sender.
        let other = if what == "patch" { &alice } else { &bob };
        let peer = TestPeer::join(&network, &[other], &url_on(other), None).unwrap();
        introduce(node, dir, common::url(&peer.output()));
        other.stop_daemon();
        let count = peer.messages().len();
        if what == "patch" {
            commit(node, dir, "patch");
            let id = submit(node, dir);
            let took = format!("Took the patch {id} that a node offered, so others can get it");
            assert!(peer.output().contains(&took), "{}", peer.output());
        } else {
            let shown = push(node, dir, "push");
            assert!(
                shown.contains("Another computer has this update too now"),
                "{shown}"
            );
        }
        let received = peer.messages().split_off(count);
        let has = |name: &str| received.iter().any(|(other, _)| other == name);
        let record = if what == "patch" { "patch" } else { "records" };
        for name in ["offer", record, "manifest", "chunk"] {
            assert!(has(name), "{name}: {}", peer.output());
        }
        assert!(!has("announcement") && !has("peers"), "{}", peer.output());

        let at_sender = url_on(node);
        let (_, sender) = at_sender.split_once("?peer=").unwrap();
        // When it joined, the other one named those whom it knows. Each message is in two files.
        for file in peer.files().split_off(2 * count) {
            let contents = fs::read(&file).unwrap();
            let contents = String::from_utf8_lossy(&contents);
            assert!(!contents.contains(sender), "{}", file.display());
        }
        start_daemon(other);
        other.unlock();
    }
    assert!(url.contains("?peer="));
}

#[test]
fn a_node_offers_its_own_patch_only_once_another_peer_does() {
    let network = Network::new();
    let (alice, _, url, bob, copy) = shared(&network, None);
    let at_bob = url_on(&bob);
    let offered = || offered_at(&network, &bob, &at_bob);
    commit(&bob, &copy, "new");
    let id = submit_later(&bob, &copy);
    assert_eq!(offered(), [FIRST_STATE, NO_PATCH]);

    // Whoever took it doesn't offer it back.
    let peer = keeper(&network, &bob, &copy, &at_bob);
    alice.stop_daemon();
    let (ok, _, error) = try_send(&bob, &id);
    assert!(!ok);
    let refused = "others who share this repo can be reached, but none of them took the patch, so it is still waiting";
    assert!(error.contains(refused), "{error}");
    let took = format!("Took the patch {id} that a node offered, but never tells others");
    assert!(peer.output().contains(&took), "{}", peer.output());
    assert_eq!(offered(), [FIRST_STATE, NO_PATCH]);
    let status = bob.status(&[]);
    let reason =
        format!("couldn't send the patch {id} yet, because nobody who shares the repo took it");
    assert!(status.contains(&reason), "{status}");

    // Without anyone else it waits too, also after a restart.
    drop(peer);
    let (ok, _, error) = try_send(&bob, &id);
    assert!(!ok && error.contains("can be reached"), "{error}");
    bob.stop_daemon();
    start_daemon(&bob);
    assert_eq!(offered(), [FIRST_STATE, NO_PATCH]);
    assert_eq!(waiting(&bob).len(), 1);

    start_daemon(&alice);
    send_now(&bob, &id);
    let patch = format!("It offers the patch {id}.");
    assert_eq!(offered(), [FIRST_STATE, &patch]);
    assert_eq!(offered_at(&network, &alice, &url), [FIRST_STATE, &patch]);
}

#[test]
fn a_node_offers_its_own_push_once_another_peer_does_or_nobody_is_there() {
    let network = Network::new();
    let (alice, repo, url, bob, copy) = shared(&network, None);
    bob.stop_daemon();
    let offered = || offered_at(&network, &alice, &url).swap_remove(0);
    let peer = keeper(&network, &alice, &repo, &url);
    let old = alice.git(&repo, &["rev-parse", "main"]);
    let shown = push(&alice, &repo, "new");
    let refused = "Others who share the repo can be reached, but none of them took it.";
    assert!(shown.contains(refused), "{shown}");
    let took = "Took the official state number 2 that a node offered, but never tells others";
    assert!(peer.output().contains(took), "{}", peer.output());
    assert_eq!(offered(), FIRST_STATE);
    let held_back = "  Official state:  number 2, signed by ";
    let status = alice.status(&[]);
    assert!(status.contains(held_back), "{status}");
    let until = "  Offered state:   number 1, until someone else offers number 2\n";
    assert!(status.contains(until), "{status}");

    // Someone new gets everything as it was before the push, while alice has the new one.
    let carol = Node::without_identity(&network);
    let carols = clone(&carol, &url, "copy");
    assert_eq!(carol.git(&carols, &["rev-parse", "HEAD"]), old);
    carol.stop_daemon();
    let listed = alice.git(&repo, &["ls-remote", "origin", "main"]);
    let new = alice.git(&repo, &["rev-parse", "main"]);
    assert!(listed.starts_with(new.trim()), "{listed}");
    // A second push changes nothing about that.
    let shown = push(&alice, &repo, "newer");
    assert!(shown.contains(refused), "{shown}");
    assert_eq!(offered(), FIRST_STATE);

    // Without anyone, nobody could get it otherwise.
    drop(peer);
    let shown = push(&alice, &repo, "newest");
    let nobody = "because nobody else who shares the repo can be reached. Others can get it whenever this computer is on";
    assert!(shown.contains(nobody), "{shown}");
    assert_eq!(offered(), "It offers the official state number 4.");
    assert!(!alice.status(&[]).contains("Offered state"));
    bob.git(&copy, &["pull", "--quiet"]);
    let newest = alice.git(&repo, &["rev-parse", "main"]);
    assert_eq!(bob.git(&copy, &["rev-parse", "HEAD"]), newest);
}

#[test]
fn a_push_that_nobody_took_is_given_to_whoever_comes_later() {
    let network = Network::new();
    let (alice, repo, url, bob, _) = shared(&network, Some(500));
    bob.stop_daemon();
    let _peer = keeper(&network, &alice, &repo, &url);
    push(&alice, &repo, "new");
    let held_back = "  Offered state:   number 1, until ";
    assert!(alice.status(&[]).contains(held_back));
    // It is still held back after a restart, as long as there is only that one.
    alice.stop_daemon();
    start_daemon(&alice);
    thread::sleep(Duration::from_secs(2));
    assert!(alice.status(&[]).contains(held_back));

    start_daemon(&bob);
    introduce(&alice, &repo, &url_on(&bob));
    wait_for_status(&bob, "  Official state:  number 2, ", true);
    wait_for_status(&alice, held_back, false);
}

#[test]
fn a_patch_that_was_due_while_the_daemon_was_stopped_is_sent_later() {
    let network = Network::new();
    let (alice, _, _, bob, copy) = shared(&network, Some(3000));
    commit(&bob, &copy, "new");
    let id = submit_later(&bob, &copy);
    bob.stop_daemon();
    let (waits, due) = waiting(&bob).swap_remove(0);
    assert_eq!(waits, id);
    while SystemTime::now() < due + Duration::from_millis(1500) {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(stored(&alice), 0);

    // It waits again first, or others could tell when this node came back.
    let back = SystemTime::now();
    start_daemon(&bob);
    wait_until_stored(&alice, 1);
    let waited = back.elapsed().unwrap();
    assert!(waited > Duration::from_secs(3), "{waited:?}");
    wait_for_status(&bob, "Waiting patch", false);
    assert_eq!(files(&alice), files(&bob));
}

#[test]
fn a_patch_is_sent_once_someone_can_be_reached_again() {
    let network = Network::new();
    let (alice, _, _, bob, copy) = shared(&network, Some(3000));
    commit(&bob, &copy, "new");
    let id = submit_later(&bob, &copy);
    alice.stop_daemon();
    let problem = format!(
        "couldn't send the patch {id} yet, because nobody who shares the repo could be reached"
    );
    wait_for_status(&bob, &problem, true);
    assert_eq!(waiting(&bob).len(), 1);
    assert_eq!(stored(&alice), 0);

    start_daemon(&alice);
    wait_until_stored(&alice, 1);
    wait_for_status(&bob, "Waiting patch", false);
}
