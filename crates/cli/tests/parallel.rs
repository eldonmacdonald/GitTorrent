//! Clones a repo from two peers at once with a real daemon, the real `git` and no Tor.
//! The peers take a while for each chunk, so that they can be stopped partway.

mod common;
#[path = "common/slow.rs"]
mod slow;

use std::fs;
use std::path::Path;
use std::time::Instant;

use common::{Network, Node, Watched, shares, url};
use gittorrent_core::url::RepoUrl;
use slow::{PER_CHUNK, Peer};

/// A repo of 10 MB that two peers share, and someone who doesn't have it.
struct Setup {
    founder: Node,
    peers: [Peer; 2],
    url: String,
    reader: Node,
}

impl Setup {
    fn new() -> Self {
        let network = Network::new();
        let founder = Node::new(&network);
        let dir = founder.repo("repo");
        // This doesn't compress.
        let mut noise = vec![0; 10_000_000];
        getrandom::fill(&mut noise).unwrap();
        fs::write(dir.join("noise"), noise).unwrap();
        founder.git(&dir, &["add", "."]);
        founder.git(&dir, &["commit", "--message=noise"]);
        let mut url = RepoUrl::parse(url(&founder.share(&dir, &[]))).unwrap();
        founder.stop_daemon();
        let peers = ["a", "b"].map(|name| Peer::new(&network, name, &founder, url.repo));
        url.peers = peers.iter().map(|peer| peer.address).collect();
        Self {
            founder,
            peers,
            url: url.to_string(),
            reader: Node::without_identity(&network),
        }
    }

    fn clone(&self) -> Watched {
        let mut git = self.reader.command("git", self.reader.home.path());
        Watched::start(git.args(["clone", "--progress", &self.url, "copy"]), "")
    }

    /// How many chunks came from each peer.
    fn shares(&self, shown: &str) -> [usize; 2] {
        let peers = self.peers.each_ref().map(|peer| peer.address.to_string());
        shares(shown, peers.each_ref().map(String::as_str))
    }
}

fn assert_complete(setup: &Setup) {
    let original = setup.founder.home.path().join("repo");
    let copy = setup.reader.home.path().join("copy");
    let read = |dir: &Path| fs::read(dir.join("noise")).unwrap();
    assert!(read(&copy) == read(&original));
    let check = ["fsck", "--full", "--strict"];
    let (ok, output, error) = setup.reader.try_git(&copy, &check);
    assert!(ok, "{error}");
    assert_eq!((output.as_str(), error.as_str()), ("", ""));
}

#[test]
fn a_clone_gets_chunks_from_two_peers_at_once() {
    let setup = Setup::new();
    let start = Instant::now();
    let mut clone = setup.clone();
    // What git does after that takes long on a busy computer.
    clone.wait_until_downloaded();
    let took = start.elapsed();
    let (ok, _, shown) = clone.finish();
    assert!(ok, "{shown}");
    assert!(shown.contains(", from 2 peers at once"), "{shown}");
    let shares = setup.shares(&shown);
    let total: usize = shares.iter().sum();
    // Both are equally fast.
    assert!(shares.iter().all(|&share| share > total / 4), "{shown}");
    // One of them would need this long.
    assert!(took < PER_CHUNK * u32::try_from(total).unwrap(), "{took:?}");
    assert_complete(&setup);
}

#[test]
fn a_clone_survives_a_peer_that_stops_partway() {
    let mut setup = Setup::new();
    let mut clone = setup.clone();
    clone.wait_until_partway();
    setup.peers[1].stop();
    let (ok, _, shown) = clone.finish();
    assert!(ok, "{shown}");
    let shares = setup.shares(&shown);
    assert!(shares[0] > shares[1], "{shown}");
    assert_complete(&setup);
}

#[test]
fn a_clone_fails_cleanly_when_all_peers_stop_partway() {
    let mut setup = Setup::new();
    let mut clone = setup.clone();
    clone.wait_until_partway();
    setup.peers.iter_mut().for_each(Peer::stop);
    let (ok, _, shown) = clone.finish();
    assert!(!ok, "{shown}");
    let error = "\nerror: couldn't reach anyone who shares this repo";
    assert!(shown.contains(error), "{shown}");
    assert!(!shown.contains("Downloaded"), "{shown}");
    assert!(!setup.reader.home.path().join("copy").exists());
    assert_eq!(setup.reader.stored_repos(), 0);
}

#[test]
fn a_clone_fails_cleanly_when_its_own_daemon_is_stopped_partway() {
    let setup = Setup::new();
    let mut clone = setup.clone();
    clone.wait_until_partway();
    let (ok, _, error) = setup.reader.gittorrent(&["daemon", "stop"], "");
    assert!(ok, "{error}");
    let (ok, _, shown) = clone.finish();
    assert!(!ok, "{shown}");
    let error = "\nerror: the daemon was stopped before this was finished.";
    assert!(shown.contains(error), "{shown}");
    assert!(!setup.reader.home.path().join("copy").exists());
    assert_eq!(setup.reader.stored_repos(), 0);
    assert!(setup.reader.daemons().is_empty());
}
