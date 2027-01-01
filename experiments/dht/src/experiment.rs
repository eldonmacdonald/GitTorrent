//! Starts the nodes, stops some of them, and measures lookups.

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use futures::future::join_all;
use futures::stream;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_net::transport::Transport;
use rand::seq::{IndexedRandom, SliceRandom};
use tokio::time::{Instant, timeout};

use crate::node::{COPIES, Node, Running, Waits};
use crate::report::{Report, Trial};

/// How many nodes the others join through.
const STARTING: usize = 3;
/// How many nodes join, or announce something, at once.
const JOIN_AT_ONCE: usize = 9;
/// How often a node tries to join, or to announce its repo, if nobody answers. Over Tor,
/// about 1 in 20 requests gets no answer in time, and those of one node often fail
/// together. Lookups are never tried again, because they are what is measured.
const ATTEMPTS: usize = 3;
/// Lookups that run at once. They are by different nodes, or at least on circuits of
/// their own.
const LOOKUPS_AT_ONCE: usize = 4;

/// How long it can take until every node can be reached.
const START_LIMIT: Duration = Duration::from_secs(20 * 60);
/// When a lookup is given up, like every other operation that can't reach anyone.
const LOOKUP_LIMIT: Duration = Duration::from_secs(3 * 60);

/// How large the experiment is.
#[derive(Debug, Clone, Copy)]
pub struct Size {
    pub nodes: usize,
    /// Half of these take place after a third of the nodes were stopped.
    pub lookups: usize,
}

/// A repo that one node announced.
struct Announced {
    repo: RepoId,
    address: OnionAddress,
    by: OnionAddress,
}

/// `connect` gives the node that keeps its files in a folder its own access to the
/// network.
pub async fn run<T: Transport>(
    size: Size,
    waits: Waits,
    dir: &Path,
    connect: impl AsyncFn(&Path) -> io::Result<T>,
    out: &mut impl Write,
) -> io::Result<Report> {
    let start = Instant::now();
    let mut nodes = Vec::new();
    for number in 0..size.nodes {
        let transport = connect(&dir.join(number.to_string())).await?;
        nodes.push(Node::start(transport, waits)?);
    }
    let count = nodes.len();
    writeln!(
        out,
        "Started {count} nodes. Waiting until all can be reached..."
    )?;
    wait_until_reachable(&nodes, waits).await?;
    writeln!(
        out,
        "All can be reached after {} s",
        start.elapsed().as_secs()
    )?;

    let retries = join(&nodes).await?;
    if retries > 0 {
        writeln!(
            out,
            "Tried again to join, because nobody answered: {retries}"
        )?;
    }
    let known = nodes.iter().map(|running| running.node.known());
    let (least, most) = (known.clone().min(), known.max());
    writeln!(
        out,
        "All joined the DHT. Each remembers {} to {} of the {} others",
        least.unwrap_or(0),
        most.unwrap_or(0),
        count - 1
    )?;

    let (repos, retries) = announce(&nodes).await?;
    if retries > 0 {
        writeln!(
            out,
            "Tried again to announce a repo, because nobody answered: {retries}"
        )?;
    }
    writeln!(
        out,
        "Announced {} repos, each to the {COPIES} nodes that are closest to it",
        repos.len()
    )?;

    let half = size.lookups / 2;
    let before = look_up(&nodes, &repos, 1..=half, out).await?;
    nodes.shuffle(&mut rand::rng());
    let stopped = count / 3;
    nodes.truncate(count - stopped);
    writeln!(out, "Stopped {stopped} of the {count} nodes")?;
    let after = look_up(&nodes, &repos, half + 1..=size.lookups, out).await?;
    Ok(Report { before, after })
}

/// Fails early if the network itself is the problem.
async fn wait_until_reachable<T: Transport>(nodes: &[Running<T>], waits: Waits) -> io::Result<()> {
    let all = nodes
        .iter()
        .map(|running| running.node.wait_until_reachable());
    let mut all = std::pin::pin!(join_all(all));
    if timeout(waits.network, &mut all).await.is_ok() {
        return Ok(());
    }
    if let Some(problem) = nodes.iter().find_map(|running| running.node.problem()) {
        return Err(io::Error::other(problem));
    }
    match timeout(START_LIMIT, all).await {
        Ok(_) => Ok(()),
        Err(_) => Err(io::Error::other("some nodes still can't be reached")),
    }
}

/// Repeats what a node does until others answered it. `attempt` returns how many did.
/// Returns how often it had to try again, or `None` if nobody ever answered.
async fn until_answered(attempt: impl AsyncFn() -> usize) -> Option<usize> {
    for retries in 0..ATTEMPTS {
        if attempt().await > 0 {
            return Some(retries);
        }
    }
    None
}

/// Lets every node join through the first few, then once more, now that all others are
/// there too. Returns how often one of them had to try again.
async fn join<T: Transport>(nodes: &[Running<T>]) -> io::Result<usize> {
    let addresses: Vec<_> = nodes.iter().map(|running| running.node.address).collect();
    let starting = &addresses[..STARTING.min(addresses.len())];
    let mut all_retries = 0;
    for _ in 0..2 {
        let joins = nodes
            .iter()
            .map(|running| until_answered(async || running.node.join(starting).await));
        // The starting nodes are the first ones, so they already know each other when
        // most of the others join.
        let retries: Vec<_> = stream::iter(joins).buffered(JOIN_AT_ONCE).collect().await;
        for retries in retries {
            all_retries +=
                retries.ok_or_else(|| io::Error::other("a node couldn't join the DHT"))?;
        }
    }
    Ok(all_retries)
}

/// Each node announces a repo, at an address that isn't its own. Also returns how often
/// one of them had to try again.
async fn announce<T: Transport>(nodes: &[Running<T>]) -> io::Result<(Vec<Announced>, usize)> {
    let announce = nodes.iter().map(async |running| {
        let hex = blake3::Hash::from(rand::random::<[u8; 32]>()).to_string();
        let repo = RepoId::parse(&hex).ok_or(io::ErrorKind::InvalidData)?;
        // Nobody connects to it.
        let address = OnionAddress::from_public_key(rand::random());
        let retries = until_answered(async || running.node.announce(repo, address).await).await;
        let retries =
            retries.ok_or_else(|| io::Error::other("a node couldn't announce its repo"))?;
        let by = running.node.address;
        Ok((Announced { repo, address, by }, retries))
    });
    let announced = stream::iter(announce).buffered(JOIN_AT_ONCE);
    let announced: Vec<io::Result<_>> = announced.collect().await;
    let mut repos = Vec::new();
    let mut all_retries = 0;
    for result in announced {
        let (repo, retries) = result?;
        repos.push(repo);
        all_retries += retries;
    }
    Ok((repos, all_retries))
}

/// Random nodes look up random repos.
async fn look_up<T: Transport>(
    nodes: &[Running<T>],
    repos: &[Announced],
    numbers: std::ops::RangeInclusive<usize>,
    out: &mut impl Write,
) -> io::Result<Vec<Trial>> {
    let lookups = numbers.map(async |number| {
        let (node, wanted) = choose(nodes, repos).ok_or_else(|| {
            io::Error::other("there are too few nodes: every one keeps every repo's entry")
        })?;
        let start = Instant::now();
        let lookup = timeout(LOOKUP_LIMIT, node.find(wanted.repo)).await.ok();
        let took = start.elapsed();
        let found = lookup
            .as_ref()
            .is_some_and(|lookup| lookup.found.contains(&wanted.address));
        Ok((
            number,
            Trial {
                found,
                took,
                lookup,
            },
        ))
    });
    let mut lookups = std::pin::pin!(stream::iter(lookups).buffer_unordered(LOOKUPS_AT_ONCE));
    let mut trials = Vec::new();
    while let Some(result) = lookups.next().await {
        let (number, trial): (usize, Trial) = result.map_err(|error: io::Error| error)?;
        writeln!(out, "Lookup {number}: {trial}")?;
        trials.push(trial);
    }
    Ok(trials)
}

/// Picks a repo, and a node that has to look for it. In a large network, a node hardly
/// ever knows one that keeps the entry. So this picks one that doesn't, if there is any,
/// and the lookup takes at least two steps.
fn choose<'a, T: Transport>(
    nodes: &'a [Running<T>],
    repos: &'a [Announced],
) -> Option<(&'a Node<T>, &'a Announced)> {
    let mut repos: Vec<_> = repos.iter().collect();
    repos.shuffle(&mut rand::rng());
    let nodes: Vec<_> = nodes.iter().map(|running| &*running.node).collect();
    let pick = |wanted: &Announced, may_know_keeper: bool| {
        let keepers: Vec<_> = nodes
            .iter()
            .filter(|node| node.keeps(wanted.repo))
            .collect();
        let asks = |node: &&&Node<T>| {
            let knows_keeper = keepers.iter().any(|keeper| node.knows(keeper.address));
            node.address != wanted.by
                && !node.keeps(wanted.repo)
                && (may_know_keeper || !knows_keeper)
        };
        let able: Vec<_> = nodes.iter().filter(asks).copied().collect();
        able.choose(&mut rand::rng()).copied()
    };
    [false, true].into_iter().find_map(|may_know_keeper| {
        let mut picks = repos
            .iter()
            .filter_map(|&wanted| Some((pick(wanted, may_know_keeper)?, wanted)));
        picks.next()
    })
}
