//! Runs `gittorrent status` on nodes with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use common::{Network, Node, url};

/// The onion address in a URL that has only one.
fn address(url: &str) -> &str {
    url.split_once("?peer=").unwrap().1
}

fn repo_id(url: &str) -> &str {
    let id = url.strip_prefix("gittorrent://").unwrap();
    id.split_once('?').unwrap().0
}

/// Where the test network has the socket for the address in a URL.
fn socket(network: &Network, url: &str) -> PathBuf {
    network.dir.path().join(address(url))
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    node.home.path().join(folder)
}

#[track_caller]
fn assert_has(status: &str, line: &str) {
    assert!(status.lines().any(|l| l == line), "{line}\n{status}");
}

/// Waits until `status` has this line, since the daemon notices some things only
/// a moment later.
#[track_caller]
fn wait_for(node: &Node, args: &[&str], line: &str) -> String {
    let start = Instant::now();
    loop {
        let status = node.status(args);
        if status.lines().any(|found| found == line) {
            return status;
        }
        assert!(start.elapsed().as_secs() < 10, "{line}\n{status}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn it_says_that_the_daemon_is_stopped_and_doesnt_start_it() {
    let network = Network::new();
    let node = Node::without_identity(&network);
    for args in [&[][..], &["--verbose"]] {
        let status = node.status(args);
        assert!(status.starts_with("Daemon: not running."), "{status}");
        assert!(status.contains("\nTor:    not connected"), "{status}");
        assert!(node.daemons().is_empty());
    }
    // It doesn't even leave a folder behind.
    assert!(!node.data_dir().exists());

    let node = Node::new(&network);
    let shared = node.share(&node.repo("repo"), &[]);
    assert!(node.status(&[]).starts_with("Daemon: running\n"));
    node.stop_daemon();
    // What is stored can still be shown, along with the same URL.
    let status = node.status(&[]);
    assert!(status.starts_with("Daemon: not running."), "{status}");
    assert_eq!(url_of(&status), url(&shared));
    assert!(status.contains("Nobody can clone from it now"), "{status}");
    assert!(node.daemons().is_empty());
}

/// The only URL that `status` shows.
fn url_of(status: &str) -> &str {
    let mut urls = status.lines().filter_map(|l| l.strip_prefix("  URL: "));
    let url = urls.next().expect(status);
    assert_eq!(urls.next(), None, "{status}");
    url
}

#[test]
fn it_says_whether_tor_is_connected() {
    let network = Network::new();
    let node = Node::new(&network);
    node.share(&node.repo("repo"), &[]);
    assert_has(&node.status(&[]), "Tor:    connected");
    network.take_down();
    let blocked = "Tor:    not connected: can't connect to the test network";
    assert_has(&node.status(&[]), blocked);
    network.bring_back();
    assert_has(&node.status(&[]), "Tor:    connected");
}

#[test]
fn the_founder_and_a_reader_see_the_repo_and_a_url_that_works() {
    let network = Network::new();
    let alice = Node::new(&network);
    let shared = alice.share(&alice.repo("repo"), &[]);
    let url = url(&shared);
    let (bob, carol) = (
        Node::without_identity(&network),
        Node::without_identity(&network),
    );
    let listed = bob.git(bob.home.path(), &["ls-remote", url]);
    // Only looking at a repo doesn't make it one of bob's.
    assert!(bob.status(&[]).contains("no repos yet"));
    clone(&bob, url, "copy");

    let id = format!("Repo {}", repo_id(url));
    let founder = alice.fingerprint();
    for node in [&alice, &bob] {
        let status = node.status(&[]);
        assert_has(&status, &id);
        assert_has(&status, &format!("  Founder:         {founder}"));
        let state = format!("  Official state:  number 1, signed by {founder}");
        assert_has(&status, &state);
        assert_has(&status, "Recent problems: none");
        // Each of them shares it at an address of their own.
        assert_eq!(url_of(&status) == url, node.data_dir() == alice.data_dir());
        assert!(status.contains("Sharing it can link you to that address"));
        let printed = carol.git(carol.home.path(), &["ls-remote", url_of(&status)]);
        assert_eq!(printed, listed);
    }
    clone(&carol, url_of(&bob.status(&[])), "copy");

    // Cloning an own repo doesn't list it twice.
    clone(&alice, url, "copy");
    assert_eq!(alice.status(&[]).matches(&id).count(), 1);
}

#[test]
fn every_repo_is_listed() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let shared = [
        alice.share(&alice.repo("one"), &[]),
        alice.share(&alice.repo("two"), &[]),
    ];
    let own = bob.share(&bob.repo("own"), &[]);
    clone(&bob, url(&shared[0]), "one");
    clone(&bob, url(&shared[1]), "two");
    let status = bob.status(&[]);
    for shared in [&shared[0], &shared[1], &own] {
        assert_has(&status, &format!("Repo {}", repo_id(url(shared))));
    }
    assert_has(&status, &format!("  URL: {}", url(&own)));
    // Nothing in the URLs shows that one node has all of these.
    let mut addresses: Vec<_> = status
        .lines()
        .filter_map(|line| line.strip_prefix("  URL: "))
        .map(address)
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    assert_eq!(addresses.len(), 3, "{status}");
    assert_eq!(bob.status(&[]), status);
}

#[test]
fn it_counts_the_peers_that_are_connected_now() {
    let network = Network::new();
    let alice = Node::new(&network);
    let shared = alice.share(&alice.repo("repo"), &[]);
    let socket = socket(&network, url(&shared));
    let count = |number| format!("  Connected peers: {number}");
    wait_for(&alice, &[], &count(0));

    // They connect, but ask for nothing.
    let peers = [(); 2].map(|()| UnixStream::connect(&socket).unwrap());
    wait_for(&alice, &[], &count(2));
    let status = alice.status(&["--verbose"]);
    let unknown = "    unknown address  connected to this node";
    assert_eq!(status.matches(unknown).count(), 2, "{status}");
    drop(peers);
    let status = wait_for(&alice, &["--verbose"], &count(0));
    assert_has(&status, "  Peers: none");
}

#[test]
fn verbose_shows_the_address_of_each_peer() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let url = url(&shared);
    let copy = clone(&bob, url, "copy");
    let onion = address(url);
    let status = bob.status(&["--verbose"]);
    assert_has(&status, &format!("    {onion}  not connected now"));
    assert!(!bob.status(&[]).contains("  Peers:"));

    // Someone answers at that address, but says nothing. Bob stays connected
    // until he gives up.
    alice.stop_daemon();
    let socket = socket(&network, url);
    fs::remove_file(&socket).unwrap();
    let _silent = UnixListener::bind(&socket).unwrap();
    thread::scope(|scope| {
        let fetch = scope.spawn(|| bob.try_git(&copy, &["fetch"]));
        let connected = format!("    {onion}  connected");
        let status = wait_for(&bob, &["--verbose"], &connected);
        assert_has(&status, "  Connected peers: 1");
        assert!(status.contains(", in use\n"), "{status}");
        assert!(!fetch.join().unwrap().0);
    });
    let status = bob.status(&["--verbose"]);
    assert_has(&status, &format!("    {onion}  not connected now"));
    assert!(!status.contains(", in use\n"), "{status}");
}

/// The lines about circuits under each repo, as pairs of the circuit and its
/// purpose.
fn circuits<'a>(status: &'a str, id: &str) -> Vec<(&'a str, &'a str)> {
    let start = status.find(&format!("Repo {id}\n")).expect(status);
    let section = status[start..].split("\n\n").next().unwrap();
    let (_, lines) = section
        .split_once("Tor circuits in the last hour:\n")
        .expect(status);
    let lines = lines.lines().map(|line| {
        assert!(line.contains(", opened 20"), "{line}");
        let (circuit, rest) = line.trim().split_once("  ").unwrap();
        (circuit, rest.split(',').next().unwrap())
    });
    lines.collect()
}

#[test]
fn verbose_shows_what_each_circuit_was_used_for() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = ["one", "two", "listed"].map(|name| alice.share(&alice.repo(name), &[]));
    let [one, two, listed] = shared.each_ref().map(|shared| url(shared));
    clone(&bob, one, "one");
    clone(&bob, two, "two");
    bob.git(bob.home.path(), &["ls-remote", listed]);

    let status = bob.status(&["--verbose"]);
    let [first, second, third] = [one, two, listed].map(|url| circuits(&status, repo_id(url)));
    let purposes = |circuits: &[(&str, &str)]| {
        let purposes: Vec<_> = circuits.iter().map(|(_, p)| p.to_string()).collect();
        purposes.join(", ")
    };
    let clone = "getting the official state, downloading, getting patches";
    assert_eq!(purposes(&first), clone, "{status}");
    assert_eq!(purposes(&second), clone, "{status}");
    // Bob doesn't have this repo, but the circuit was still opened for it.
    assert_eq!(purposes(&third), "getting the official state", "{status}");
    assert!(!bob.status(&[]).contains(repo_id(listed)));

    let mut all: Vec<_> = [first, second, third].concat();
    all.sort_unstable();
    all.dedup_by_key(|(circuit, _)| *circuit);
    assert_eq!(all.len(), 7, "{status}");

    let status = alice.status(&["--verbose"]);
    let answered = circuits(&status, repo_id(one));
    let answers = answered.iter().filter(|(_, p)| *p == "answering a peer");
    assert_eq!(answers.count(), 3, "{status}");
}

#[test]
fn recent_problems_have_a_time_and_a_reason() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let url = url(&shared);
    let problems = |status: &str| {
        let (_, problems) = status.split_once("Recent problems:\n").expect(status);
        problems.lines().map(str::to_owned).collect::<Vec<_>>()
    };

    // The pack is damaged, so the chunk that alice sends is wrong.
    let packs = alice
        .data_dir()
        .join("repos")
        .join(repo_id(url))
        .join("packs");
    let mut files = fs::read_dir(packs).unwrap().map(|f| f.unwrap().path());
    let pack = files.find(|f| f.extension().unwrap() == "pack").unwrap();
    let mut content = fs::read(&pack).unwrap();
    content[20] ^= 1;
    fs::write(&pack, content).unwrap();
    let args = ["clone", url, "copy"];
    assert!(!bob.try_git(bob.home.path(), &args).0);
    let status = bob.status(&[]);
    let [dropped] = &problems(&status)[..] else {
        panic!("{status}")
    };
    let expected = format!(
        "repo {}: dropped the peer {}: a chunk doesn't match its manifest",
        repo_id(url),
        address(url)
    );
    let (time, what) = dropped.trim().split_once("  ").unwrap();
    assert_eq!(what, expected);
    // Such as "2026-12-29 21:30:05 UTC".
    assert!(time.starts_with("20") && time.ends_with(" UTC") && time.len() == 23);
    // It couldn't be cloned, so bob doesn't have it.
    assert!(status.contains("no repos yet"), "{status}");

    alice.stop_daemon();
    assert!(!bob.try_git(bob.home.path(), &args).0);
    let problems = problems(&bob.status(&[]));
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems[0].contains("couldn't reach anyone"),
        "{problems:?}"
    );
    assert_eq!(&problems[1], dropped);
}

#[test]
fn a_damaged_repo_is_reported_and_the_others_are_still_shown() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let own = bob.share(&bob.repo("own"), &[]);
    let copy = clone(&bob, url(&shared), "copy");
    let good = bob.status(&[]);
    let folder = bob.data_dir().join("repos").join(repo_id(url(&shared)));
    fs::write(folder.join("state"), "wrong").unwrap();
    let status = bob.status(&[]);
    let damaged = format!("{} is damaged.", folder.display());
    assert!(
        status.contains(&format!("  Problem: {damaged}")),
        "{status}"
    );
    assert_has(&status, &format!("  URL: {}", url(&own)));
    // Bob still gets the repo from others, and the advice works.
    let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
    assert!(ok, "{error}");
    let warning = format!("warning: others can't get this from this computer: {damaged}");
    assert!(error.contains(&warning), "{error}");
    fs::rename(&folder, bob.home.path().join("damaged")).unwrap();
    bob.git(&copy, &["fetch"]);
    assert_eq!(bob.status(&[]), good);

    // The daemon can't serve this one after a restart.
    bob.stop_daemon();
    let file = bob
        .data_dir()
        .join("repos")
        .join(repo_id(url(&own)))
        .join("state");
    fs::write(file, "wrong").unwrap();
    bob.git(&copy, &["fetch"]);
    let status = bob.status(&[]);
    assert_eq!(status.matches("is damaged").count(), 2, "{status}");
    assert!(
        status.contains(": this node can't serve the repo: "),
        "{status}"
    );
}
