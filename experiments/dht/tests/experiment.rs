//! TEST ONLY: runs the whole experiment on this computer, without Tor.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dht_experiment::experiment::{Size, run};
use dht_experiment::message::{self, Answer, Request};
use dht_experiment::node::{Node, Running, Waits};
use dht_experiment::report::Trial;
use dht_experiment::table::Key;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_net::loopback::Loopback;
use gittorrent_net::transport::{Host, Network, Transport};
use tempfile::TempDir;

const WAITS: Waits = Waits {
    slow: Duration::from_millis(200),
    answer: Duration::from_secs(2),
    retry: Duration::from_millis(50),
    network: Duration::from_millis(300),
};

fn loopback(network: &Path, node: impl Into<PathBuf>) -> Loopback {
    Loopback {
        network: network.to_owned(),
        node: node.into(),
    }
}

fn start(network: &TempDir, count: usize) -> Vec<Running<Loopback>> {
    let start =
        |number: usize| Node::start(loopback(network.path(), number.to_string()), WAITS).unwrap();
    (0..count).map(start).collect()
}

async fn join(nodes: &[Running<Loopback>]) {
    let starting = [nodes[0].node.address];
    for _ in 0..2 {
        for running in nodes {
            running.node.join(&starting).await;
        }
    }
}

fn repo() -> RepoId {
    RepoId::parse(&"ab".repeat(32)).unwrap()
}

fn address() -> OnionAddress {
    OnionAddress::from_public_key([7; 32])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_experiment_measures_lookups_before_and_after_nodes_stop() {
    let network = tempfile::tempdir().unwrap();
    let size = Size {
        nodes: 30,
        lookups: 100,
    };
    let connect = async |dir: &Path| Ok(loopback(network.path(), dir));
    let mut output = Vec::new();
    let report = run(size, WAITS, Path::new("nodes"), connect, &mut output)
        .await
        .unwrap();
    let output = String::from_utf8(output).unwrap();
    println!("{output}\n{report}");

    assert!(output.contains("Stopped 10 of the 30 nodes"), "{output}");
    assert_eq!(
        output
            .lines()
            .filter(|line| line.starts_with("Lookup "))
            .count(),
        100
    );
    assert_eq!((report.before.len(), report.after.len()), (50, 50));
    // Nothing is lost while every node runs. Later, most are still found, but how many
    // depends on which nodes happened to stop.
    let found = |trials: &[Trial]| trials.iter().filter(|trial| trial.found).count();
    assert_eq!(found(&report.before), 50, "{report}");
    assert!(found(&report.after) >= 10, "{report}");

    let lookups = || {
        report
            .before
            .iter()
            .chain(&report.after)
            .filter_map(|trial| trial.lookup.as_ref())
    };
    assert!(lookups().all(|lookup| lookup.steps >= 2), "{report}");
    let failed = |trials: &[Trial]| {
        let lookups = trials.iter().filter_map(|trial| trial.lookup.as_ref());
        lookups.map(|lookup| lookup.failed).sum::<usize>()
    };
    assert_eq!(failed(&report.before), 0, "{report}");
    assert!(failed(&report.after) > 0, "{report}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_remember_only_some_of_the_others() {
    let network = tempfile::tempdir().unwrap();
    let nodes = start(&network, 30);
    join(&nodes).await;
    for running in &nodes {
        let known = running.node.known();
        assert!((3..=16).contains(&known), "{known}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_outlives_nodes_that_keep_it() {
    let network = tempfile::tempdir().unwrap();
    let mut nodes = start(&network, 12);
    join(&nodes).await;
    assert_eq!(nodes[1].node.announce(repo(), address()).await, 4);
    let keepers = |nodes: &[Running<Loopback>]| {
        nodes
            .iter()
            .filter(|running| running.node.keeps(repo()))
            .count()
    };
    assert_eq!(keepers(&nodes), 4);

    // All but one of them stop.
    while keepers(&nodes) > 1 {
        let keeper = nodes.iter().position(|running| running.node.keeps(repo()));
        nodes.remove(keeper.unwrap());
    }
    let asks = nodes.iter().find(|running| !running.node.keeps(repo()));
    let lookup = asks.unwrap().node.find(repo()).await;
    assert_eq!(lookup.found, [address()]);
}

/// Sends one request to a node, and returns the answer.
async fn ask(network: &TempDir, node: OnionAddress, request: Request) -> Answer {
    let outside = loopback(network.path(), "outside");
    let mut stream = outside.connect(node).await.unwrap();
    message::send(&mut stream, &request).await.unwrap();
    message::receive(&mut stream).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_never_answer_dont_hold_up_a_lookup() {
    let network = tempfile::tempdir().unwrap();
    let nodes = start(&network, 2);
    let (asks, keeper) = (&nodes[0].node, &nodes[1].node);
    // These accept connections, but nothing reads what arrives.
    let silent: Vec<_> = (0..20)
        .map(|number| loopback(network.path(), format!("silent {number}")))
        .map(|node| node.host(repo()).unwrap())
        .collect();
    for address in [keeper.address]
        .into_iter()
        .chain(silent.iter().map(|host| host.address))
    {
        ask(&network, asks.address, Request::Join(address, address)).await;
    }
    let known = asks.known();
    assert!(known > 4, "{known}");

    // A repo that is closer to all the silent nodes than to the one that knows it.
    let ids = (0..=u8::MAX).flat_map(|a| (0..=u8::MAX).map(move |b| format!("{a:02x}{b:02x}")));
    let mut repos = ids.map(|id| RepoId::parse(&id.repeat(16)).unwrap());
    let is_last = |repo: &RepoId| {
        let distance = |address| Key::of(address).distance(&Key::of(repo));
        let silent = silent.iter().map(|host| host.address);
        let mut known = silent.filter(|&address| asks.knows(address));
        known.all(|address| distance(address) < distance(keeper.address))
    };
    let repo = repos.find(is_last).unwrap();
    let noted = ask(&network, keeper.address, Request::Announce(repo, address())).await;
    assert_eq!(noted, Answer::Noted);

    let start = Instant::now();
    assert_eq!(asks.find(repo).await.found, [address()]);
    let took = start.elapsed();
    assert!(took >= WAITS.slow && took < WAITS.answer, "{took:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_that_nobody_announced_is_not_found() {
    let network = tempfile::tempdir().unwrap();
    let nodes = start(&network, 8);
    join(&nodes).await;
    let lookup = nodes[1].node.find(repo()).await;
    assert_eq!(lookup.found, []);
    assert!(!lookup.answers.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_node_cant_be_reached_and_is_forgotten() {
    let network = tempfile::tempdir().unwrap();
    let mut nodes = start(&network, 2);
    join(&nodes).await;
    assert_eq!(nodes[0].node.known(), 1);
    nodes.pop();
    // Its address closes a moment later.
    let mut lookup = nodes[0].node.find(repo()).await;
    while lookup.failed == 0 {
        lookup = nodes[0].node.find(repo()).await;
    }
    assert_eq!(nodes[0].node.known(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_experiment_says_why_it_cant_start() {
    let network = tempfile::tempdir().unwrap();
    let size = Size {
        nodes: 6,
        lookups: 2,
    };
    let connect = async |_: &Path| Err::<Loopback, _>(io::Error::other("no space"));
    let result = run(size, WAITS, network.path(), connect, &mut Vec::new()).await;
    assert_eq!(result.err().unwrap().to_string(), "no space");

    let missing = network.path().join("missing");
    let connect = async |dir: &Path| Ok(loopback(&missing, dir));
    let result = run(size, WAITS, network.path(), connect, &mut Vec::new()).await;
    let error = result.err().unwrap().to_string();
    assert_eq!(error, "can't connect to the test network");
}

/// Can't reach any other node the first few times.
struct Unlucky {
    transport: Loopback,
    own: OnceLock<OnionAddress>,
    failures_left: AtomicUsize,
}

impl Transport for Unlucky {
    type Stream = <Loopback as Transport>::Stream;

    async fn connect(&self, peer: OnionAddress) -> io::Result<Self::Stream> {
        let one_less = |left: usize| left.checked_sub(1);
        // It always reaches itself, which shows that others can reach it.
        if self.own.get() != Some(&peer)
            && self
                .failures_left
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, one_less)
                .is_ok()
        {
            return Err(ErrorKind::TimedOut.into());
        }
        self.transport.connect(peer).await
    }

    fn host(&self, repo: RepoId) -> io::Result<Host<Self::Stream>> {
        let host = self.transport.host(repo)?;
        self.own.set(host.address).unwrap();
        Ok(host)
    }

    fn problem(&self) -> Option<String> {
        self.transport.problem()
    }

    async fn network(&self) -> Network {
        self.transport.network().await
    }

    fn circuit(&self, stream: &Self::Stream) -> Option<String> {
        self.transport.circuit(stream)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_nobody_answers_tries_again() {
    let size = Size {
        nodes: 8,
        lookups: 2,
    };
    let try_with = async |failures: usize| {
        let network = tempfile::tempdir().unwrap();
        let connect = async |dir: &Path| {
            // Only the last node is unlucky. It joins through three others.
            let failures = if dir.ends_with("7") { failures } else { 0 };
            Ok(Unlucky {
                transport: loopback(network.path(), dir),
                own: OnceLock::new(),
                failures_left: failures.into(),
            })
        };
        let mut output = Vec::new();
        let result = run(size, WAITS, Path::new("nodes"), connect, &mut output).await;
        (result, String::from_utf8(output).unwrap())
    };
    let retried = "Tried again to join, because nobody answered: ";
    let (result, output) = try_with(0).await;
    assert!(result.is_ok(), "{output}");
    assert!(!output.contains(retried), "{output}");
    let (result, output) = try_with(6).await;
    assert!(result.is_ok(), "{output}");
    assert!(output.contains(&format!("{retried}2\n")), "{output}");
    // It doesn't go on forever.
    let (result, _) = try_with(1000).await;
    let error = result.err().unwrap().to_string();
    assert_eq!(error, "a node couldn't join the DHT");
}
