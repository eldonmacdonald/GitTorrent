//! Gets a repo from the peers that have it.

mod download;

use std::pin::pin;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{PatchId, Records, RepoId, State};
use gittorrent_core::url::RepoUrl;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::protocol::{self, Error, Offered, Source};
use crate::transport::Transport;

pub use download::{Piece, Progress, Share, Summary, download, receive_packs};

/// How long to keep trying to reach other nodes, or to be reached by them.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// Connections that fail are tried again for this long. Someone who just
    /// started sharing can take a moment to become reachable.
    pub retry: Duration,
    pub pause: Duration,
    /// What takes longer than this may be stuck, so something else is tried
    /// alongside it.
    pub slow: Duration,
    /// A connection over which nothing complete arrives for this long is lost.
    pub stall: Duration,
    /// Everything is given up after this long without progress. Commands must
    /// end within 3 minutes of a problem.
    pub give_up: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            retry: Duration::from_secs(60),
            pause: Duration::from_secs(3),
            slow: Duration::from_secs(20),
            stall: Duration::from_secs(60),
            give_up: Duration::from_secs(150),
        }
    }
}

/// How often to offer a peer the same thing, if it accepts but then doesn't have it.
const MAX_OFFERS: usize = 3;

/// What `fetch_records` got.
#[derive(Debug)]
pub struct Fetched {
    pub records: Records,
    /// The state that they prove.
    pub state: State,
    /// Those who gave genuine records, even if they were older.
    pub answered: Vec<OnionAddress>,
    /// Those of them who have this state, or one with the same number.
    pub newest: Vec<OnionAddress>,
    /// Others who share the repo, according to them.
    pub others: Vec<OnionAddress>,
}

/// Asks every peer in the URL at once, and returns the genuine records with the
/// highest state number. Once one peer has answered, the others have only
/// `waits.slow` left, since they may be offline. If there are no genuine records, it
/// returns the reason to tell the user.
pub async fn fetch_records(
    transport: &impl Transport,
    url: &RepoUrl,
    waits: Waits,
) -> Result<Fetched, String> {
    let mut peers = Peers::new(url)?;
    let wanted = WantedRecords {
        repo: url.repo,
        wait_for_peers: Some(waits.slow),
    };
    let mut asking = peers.start_asking(transport, waits, &wanted);
    let mut until = Instant::now() + waits.give_up;
    let mut newest: Option<(Records, State)> = None;
    let mut answered = Vec::new();
    let mut others = Vec::new();
    while let Ok(Some((peer, result))) = timeout_at(until, asking.next()).await {
        match result {
            Some(Ok((_, (answer, known)))) => {
                answered.push((peer, answer.1.number));
                match known {
                    Ok(known) => others.extend(known),
                    // Its records are still good.
                    Err(Error::Connection(_)) => {}
                    Err(error) => transport.report(Some(peer), &error.to_string()),
                }
                let is_newer = |(_, newest): &(Records, State)| answer.1.number > newest.number;
                if newest.is_none() {
                    until = until.min(Instant::now() + waits.slow);
                }
                if newest.as_ref().is_none_or(is_newer) {
                    newest = Some(answer);
                }
            }
            Some(Err(error)) => peers.blame(transport, peer, &error),
            None => {}
        }
    }
    let (records, state) = newest.ok_or_else(|| peers.why_nobody_answered(transport))?;
    let has_newest = |&&(_, number): &&(OnionAddress, u64)| number == state.number;
    let newest = answered.iter().filter(has_newest);
    Ok(Fetched {
        newest: newest.map(|&(peer, _)| peer).collect(),
        answered: answered.into_iter().map(|(peer, _)| peer).collect(),
        records,
        state,
        others,
    })
}

/// Asks a peer who else shares a repo, after telling it this node's own address, if that
/// is given. Returns `None` if the peer can't be reached.
pub async fn find_peers(
    transport: &impl Transport,
    peer: OnionAddress,
    repo: RepoId,
    own: Option<OnionAddress>,
    waits: Waits,
) -> Option<Result<Vec<OnionAddress>, Error>> {
    let wanted = WantedPeers { repo, own };
    let asked = timeout(waits.give_up, ask(transport, peer, waits, &wanted)).await;
    Some(asked.ok()??.map(|(_, peers)| peers))
}

/// Connects to a peer and asks which patches it has. The patches can then be asked for over
/// the same connection. Returns `None` if the peer can't be reached.
pub async fn find_patches<T: Transport>(
    transport: &T,
    peer: OnionAddress,
    repo: RepoId,
    waits: Waits,
) -> Option<Result<(T::Stream, Vec<PatchId>), Error>> {
    let wanted = WantedPatches(repo);
    let asked = timeout(waits.give_up, ask(transport, peer, waits, &wanted)).await;
    asked.ok()?
}

/// Something that a peer may not have yet.
#[derive(Debug, Clone)]
pub enum Gift {
    /// A state, and the records that prove it.
    State(State, Records),
    Patch(RepoId, PatchId),
}

impl Gift {
    fn repo(&self) -> RepoId {
        match self {
            Self::State(state, _) => state.repo,
            Self::Patch(repo, _) => *repo,
        }
    }

    fn offer(&self) -> Offer {
        let offered = match self {
            Self::State(state, _) => Offered::State(state.number),
            Self::Patch(_, patch) => Offered::Patch(*patch),
        };
        Offer(self.repo(), offered)
    }

    /// Whether a peer now offers this to others, or a newer state. Returns `None` if the peer
    /// doesn't answer.
    async fn is_at(
        &self,
        transport: &impl Transport,
        peer: OnionAddress,
        waits: Waits,
    ) -> Option<bool> {
        match self {
            Self::State(state, records) => {
                let check = WantedRecords {
                    repo: state.repo,
                    wait_for_peers: None,
                };
                let (_, ((found, newest), _)) = ask(transport, peer, waits, &check).await?.ok()?;
                Some(newest.number > state.number || found.state == records.state)
            }
            Self::Patch(repo, patch) => {
                let wanted = WantedPatches(*repo);
                let (_, patches) = ask(transport, peer, waits, &wanted).await?.ok()?;
                Some(patches.contains(patch))
            }
        }
    }
}

/// What came of giving something to a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Given {
    /// The peer really offers it to others now.
    Has,
    /// The peer can be reached, but doesn't offer it, or doesn't answer any more when it is
    /// asked about that. Otherwise, a bad peer could look like one that is offline.
    Refused,
    /// The peer can't be reached, or doesn't share the repo.
    Failed,
}

/// Gives something to a peer, along with everything in `source` that it needs for that.
/// It never learns this node's address.
pub async fn give(
    transport: &impl Transport,
    peer: OnionAddress,
    gift: &Gift,
    source: &(impl Source + Sync),
    waits: Waits,
) -> Given {
    let offer = gift.offer();
    let mut until = Instant::now() + waits.give_up;
    for _ in 0..MAX_OFFERS {
        let offered = timeout_at(until, ask(transport, peer, waits, &offer)).await;
        let accepted = match offered {
            Ok(Some(Ok((mut stream, true)))) => {
                // The peer closes the connection once it has everything. Whether that
                // is so shows below.
                let _ = protocol::serve(&mut stream, gift.repo(), source).await;
                // This took as long as there was progress.
                until = Instant::now() + waits.give_up.saturating_sub(waits.stall);
                true
            }
            Ok(Some(Ok((_, false)))) => false,
            Ok(Some(Err(error))) => {
                transport.report(Some(peer), &error.to_string());
                return Given::Failed;
            }
            Ok(None) | Err(_) => return Given::Failed,
        };
        match timeout_at(until, gift.is_at(transport, peer, waits)).await {
            Ok(Some(true)) => return Given::Has,
            Ok(Some(false)) => {}
            Ok(None) | Err(_) => return Given::Refused,
        }
        if !accepted {
            break;
        }
        sleep(waits.pause).await;
    }
    Given::Refused
}

/// Fails if a peer sends nothing complete for too long.
pub async fn in_time<T>(
    waits: Waits,
    exchange: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    match timeout(waits.stall, exchange).await {
        Ok(result) => result,
        Err(elapsed) => Err(Error::Connection(elapsed.into())),
    }
}

/// Waits until other nodes can reach the address of a `Host`. If they can't, it
/// returns the reason to tell the user.
pub async fn wait_until_reachable(
    transport: &impl Transport,
    address: OnionAddress,
    mut reachable: watch::Receiver<bool>,
    waits: Waits,
) -> Result<(), String> {
    let reported = async {
        // An error means that nothing will change any more.
        if reachable.wait_for(|&reachable| reachable).await.is_err() {
            std::future::pending().await
        }
    };
    // Arti publishes an address to 16 relays, and says that it is reachable
    // only after all of them answered or 5 minutes passed. Others can often
    // connect long before that, so this tries the same. An attempt that is stuck
    // doesn't stop later ones, as in `ask`.
    let checked = async {
        let mut attempts = FuturesUnordered::new();
        loop {
            tokio::select! {
                () = sleep(waits.slow) => attempts.push(transport.connect(address)),
                Some(result) = attempts.next() => if result.is_ok() { break },
            }
        }
    };
    let wait = async {
        tokio::select! {
            () = reported => {}
            () = checked => {}
        }
    };
    timeout(waits.give_up, wait).await.map_err(|_| {
        let reason = transport
            .problem()
            .unwrap_or_else(|| "Tor is taking unusually long to set up its address".to_owned());
        transport.report(None, &reason);
        reason
    })
}

/// Something to ask peers for.
trait Wanted: Sync {
    type Answer: Send;

    fn ask<S>(&self, stream: &mut S) -> impl Future<Output = Result<Self::Answer, Error>> + Send
    where
        S: AsyncRead + AsyncWrite + Send + Unpin;
}

struct WantedRecords {
    repo: RepoId,
    /// How long to wait for the addresses of other peers after the records arrived.
    /// Without this, it doesn't ask for them.
    wait_for_peers: Option<Duration>,
}

impl Wanted for WantedRecords {
    type Answer = ((Records, State), Result<Vec<OnionAddress>, Error>);

    async fn ask<S>(&self, stream: &mut S) -> Result<Self::Answer, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let records = protocol::request_records(stream, self.repo).await?;
        let Some(wait) = self.wait_for_peers else {
            return Ok((records, Ok(Vec::new())));
        };
        let peers = timeout(wait, protocol::request_peers(stream, self.repo)).await;
        let peers = peers.unwrap_or_else(|elapsed| Err(Error::Connection(elapsed.into())));
        Ok((records, peers))
    }
}

struct WantedPeers {
    repo: RepoId,
    /// The address to announce first.
    own: Option<OnionAddress>,
}

impl Wanted for WantedPeers {
    type Answer = Vec<OnionAddress>;

    async fn ask<S>(&self, stream: &mut S) -> Result<Vec<OnionAddress>, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        if let Some(own) = self.own {
            protocol::announce(stream, self.repo, own).await?;
        }
        protocol::request_peers(stream, self.repo).await
    }
}

struct WantedPatches(RepoId);

impl Wanted for WantedPatches {
    type Answer = Vec<PatchId>;

    async fn ask<S>(&self, stream: &mut S) -> Result<Vec<PatchId>, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        protocol::request_patches(stream, self.0).await
    }
}

struct Offer(RepoId, Offered);

impl Wanted for Offer {
    /// Whether the peer accepted it.
    type Answer = bool;

    async fn ask<S>(&self, stream: &mut S) -> Result<bool, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        protocol::offer(stream, self.0, self.1).await
    }
}

struct WantedManifest(PackId);

impl Wanted for WantedManifest {
    type Answer = Manifest;

    async fn ask<S>(&self, stream: &mut S) -> Result<Manifest, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        protocol::request_manifest(stream, self.0).await
    }
}

/// Those who may have the repo.
struct Peers {
    /// Without those that gave a wrong answer.
    addresses: Vec<OnionAddress>,
    /// What was wrong with the last wrong answer.
    reason: Option<String>,
    /// Whether `gittorrent status` shows that already.
    is_reported: bool,
}

impl Peers {
    fn new(url: &RepoUrl) -> Result<Self, String> {
        if url.peers.is_empty() {
            return Err("the URL doesn't say where to find this repo. Ask whoever shared it for the complete URL, which contains '?peer='".to_owned());
        }
        Ok(Self {
            addresses: url.peers.clone(),
            reason: None,
            is_reported: false,
        })
    }

    /// Stops asking a peer that gave a wrong answer.
    fn blame(&mut self, transport: &impl Transport, peer: OnionAddress, error: &Error) {
        // A peer that is only behind did nothing wrong, and others may have the rest.
        self.is_reported = !matches!(error, Error::UnknownPack);
        if self.is_reported {
            transport.report(Some(peer), &error.to_string());
        }
        self.addresses.retain(|&address| address != peer);
        self.reason = Some(format!("couldn't get this repo from a peer: {error}"));
    }

    /// Connects to every peer at once. Each one gives its address and what `ask`
    /// returns for it.
    fn start_asking<'a, T: Transport, W: Wanted>(
        &self,
        transport: &'a T,
        waits: Waits,
        wanted: &'a W,
    ) -> FuturesUnordered<impl Future<Output = Asked<T::Stream, W::Answer>> + use<'a, T, W>> {
        let addresses = self.addresses.iter();
        addresses
            .map(|&peer| async move { (peer, ask(transport, peer, waits, wanted).await) })
            .collect()
    }

    /// The reason to tell the user when no peer gave a good answer.
    fn why_nobody_answered(&mut self, transport: &impl Transport) -> String {
        // A wrong answer says more than the lack of one.
        if let Some(reason) = self.reason.take() {
            if !self.is_reported {
                transport.report(None, &reason);
            }
            return reason;
        }
        let reason = transport
            .problem()
            .unwrap_or_else(|| "couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later".to_owned());
        transport.report(None, &reason);
        reason
    }
}

/// A peer, and what `ask` returned for it.
type Asked<S, A> = (OnionAddress, Option<Result<(S, A), Error>>);

/// Asks a peer until it answers. Returns `None` if it can't be reached.
async fn ask<T: Transport, W: Wanted>(
    transport: &T,
    peer: OnionAddress,
    waits: Waits,
    wanted: &W,
) -> Option<Result<(T::Stream, W::Answer), Error>> {
    let retry_until = Instant::now() + waits.retry;
    // Tor can spend 2 minutes on one attempt if it begins just before the peer
    // comes online. Meanwhile, a new attempt would succeed within seconds.
    let mut attempts = FuturesUnordered::new();
    let mut next = pin!(sleep(Duration::ZERO));
    loop {
        let retry = Instant::now() < retry_until;
        if !retry && attempts.is_empty() {
            return None;
        }
        tokio::select! {
            () = &mut next, if retry => {
                attempts.push(async {
                    let mut stream = transport.connect(peer).await?;
                    let answer = wanted.ask(&mut stream).await?;
                    Ok((stream, answer))
                });
                next.as_mut().reset(Instant::now() + waits.slow);
            }
            Some(result) = attempts.next() => match result {
                Err(Error::Connection(_)) => {
                    let soon = Instant::now() + waits.pause;
                    let at = next.deadline().min(soon);
                    next.as_mut().reset(at);
                }
                result => return Some(result),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use gittorrent_core::chunks::CHUNK_SIZE;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::loopback::Loopback;
    use crate::monitor::{Activity, Monitor, Monitored, Purpose};
    use crate::protocol::Source;
    use crate::transport::{Host, Network};

    const WAITS: Waits = Waits {
        retry: Duration::from_secs(1),
        pause: Duration::from_millis(10),
        // Long enough that a busy computer doesn't look like a peer that is stuck.
        slow: Duration::from_millis(500),
        stall: Duration::from_millis(1500),
        give_up: Duration::from_secs(4),
    };

    #[derive(Clone)]
    struct Repo {
        state: State,
        records: Records,
        packs: Vec<Vec<u8>>,
        /// Which chunks of the first pack this node sends wrong, or fails to
        /// send at all.
        wrong: Option<usize>,
        fails_at: fn(usize) -> bool,
    }

    impl Source for Repo {
        fn records(&self) -> io::Result<Records> {
            Ok(self.records.clone())
        }

        fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
            let mut manifests = self.packs.iter().map(|p| Manifest::of(&p[..]).unwrap());
            Ok(manifests.find(|manifest| manifest.id() == id))
        }

        fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            let position = self.state.packs.iter().position(|&pack| pack == id);
            let position = position.unwrap();
            if position == 0 && (self.fails_at)(index) {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let chunk = self.packs[position].chunks(CHUNK_SIZE).nth(index);
            let mut chunk = chunk.map(<[u8]>::to_owned);
            if let Some(chunk) = &mut chunk
                && position == 0
                && self.wrong == Some(index)
            {
                chunk[0] ^= 1;
            }
            Ok(chunk)
        }
    }

    /// Has a pack with three chunks and one with a single chunk.
    fn new_repo() -> Repo {
        new_repo_of(&Identity::generate(Nickname::parse("alice").unwrap()).unwrap())
    }

    fn new_repo_of(alice: &Identity) -> Repo {
        let numbers = (0u32..).flat_map(u32::to_le_bytes);
        let first = numbers.take(2 * CHUNK_SIZE + 10).collect();
        new_repo_with(alice, vec![first, b"second".to_vec()])
    }

    fn new_repo_with(alice: &Identity, packs: Vec<Vec<u8>>) -> Repo {
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let ids = packs
            .iter()
            .map(|pack| Manifest::of(&pack[..]).unwrap().id());
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: ids.collect(),
        };
        let records = Records::new(&genesis, &state, alice);
        Repo {
            state,
            records,
            packs,
            wrong: None,
            fails_at: |_| false,
        }
    }

    fn node(network: &Path, name: &str) -> Loopback {
        Loopback {
            network: network.to_owned(),
            node: name.into(),
        }
    }

    /// Gives what is in `source` to everyone who asks for `repo`.
    fn serve(
        host: Host<tokio::net::UnixStream>,
        repo: RepoId,
        source: impl Source + Clone + Send + Sync + 'static,
    ) -> JoinHandle<()> {
        let mut connections = host.connections;
        tokio::spawn(async move {
            while let Some(mut stream) = connections.next().await {
                let source = source.clone();
                tokio::spawn(async move {
                    let _ = protocol::serve(&mut stream, repo, &source).await;
                });
            }
        })
    }

    fn network() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    async fn fetch(network: &Path, repo: RepoId, peers: &[OnionAddress]) -> Result<State, String> {
        let url = RepoUrl {
            repo,
            peers: peers.to_vec(),
        };
        let fetched = fetch_records(&node(network, "reader"), &url, WAITS).await;
        fetched.map(|fetched| fetched.state)
    }

    #[tokio::test]
    async fn one_honest_peer_is_enough() {
        let network = network();
        let (repo, other) = (new_repo(), new_repo());
        let id = repo.state.repo;
        let host = |name| node(network.path(), name).host(id).unwrap();

        let (offline, liar, honest) = (host("offline"), host("liar"), host("honest"));
        let peers = [offline.address, liar.address, honest.address];
        drop(offline);
        serve(liar, id, other);
        let honest_node = node(network.path(), "honest");
        drop(honest);

        // The honest one becomes reachable only after a moment.
        let source = repo.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(100)).await;
            serve(honest_node.host(id).unwrap(), id, source);
        });
        assert_eq!(fetch(network.path(), id, &peers).await, Ok(repo.state));
    }

    /// The same repo after a push.
    fn next(repo: &Repo, alice: &Identity) -> Repo {
        let mut state = repo.state.clone();
        state.number += 1;
        Repo {
            records: Records {
                state: state.sign(alice),
                ..repo.records.clone()
            },
            state,
            ..repo.clone()
        }
    }

    #[tokio::test]
    async fn the_newest_genuine_state_wins_whoever_answers_first() {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let old = new_repo_of(&alice);
        let new = next(&old, &alice);
        // It has the highest number, but isn't signed by a maintainer.
        let mallory = Identity::generate(Nickname::parse("mallory").unwrap()).unwrap();
        let forged = next(&new, &mallory);
        let id = old.state.repo;
        for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0]] {
            let network = network();
            let sources = [&old, &new, &forged];
            let mut peers = [None; 3];
            for (delay, which) in (0u32..).zip(order) {
                let node = node(network.path(), &which.to_string());
                let host = node.host(id).unwrap();
                peers[which] = Some(host.address);
                let source = sources[which].clone();
                tokio::spawn(async move {
                    sleep(WAITS.slow / 5 * delay).await;
                    serve(host, id, source);
                });
            }
            let peers = peers.map(Option::unwrap);
            let state = fetch(network.path(), id, &peers).await;
            assert_eq!(state.as_ref(), Ok(&new.state), "{order:?}");
            let problems = watch(network.path(), id, &peers).await.problems;
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].peer, Some(peers[2]));
        }
    }

    #[tokio::test]
    async fn tells_who_has_the_newest_state() {
        let network = network();
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let old = new_repo_of(&alice);
        let new = next(&old, &alice);
        let id = old.state.repo;
        let addresses = [("a", &new), ("b", &old), ("c", &new)].map(|(name, source)| {
            let host = node(network.path(), name).host(id).unwrap();
            let address = host.address;
            serve(host, id, source.clone());
            address
        });
        let url = RepoUrl {
            repo: id,
            peers: addresses.to_vec(),
        };
        let fetched = fetch_records(&node(network.path(), "reader"), &url, WAITS).await;
        let fetched = fetched.unwrap();
        assert_eq!(fetched.answered.len(), 3);
        assert_eq!(fetched.newest.len(), 2);
        assert!(!fetched.newest.contains(&addresses[1]));
    }

    #[tokio::test]
    async fn a_peer_that_never_answers_delays_the_others_only_a_little() {
        let network = network();
        let repo = new_repo();
        let id = repo.state.repo;
        let silent = node(network.path(), "silent").host(id).unwrap();
        let honest = node(network.path(), "honest").host(id).unwrap();
        let peers = [silent.address, honest.address];
        serve(honest, id, repo.clone());
        let start = Instant::now();
        assert_eq!(fetch(network.path(), id, &peers).await, Ok(repo.state));
        let took = start.elapsed();
        assert!(took >= WAITS.slow && took < WAITS.give_up / 2, "{took:?}");
    }

    #[tokio::test]
    async fn says_what_is_wrong_with_an_answer_even_if_other_peers_are_offline() {
        let network = network();
        let (repo, other) = (new_repo(), new_repo());
        let host = |name| node(network.path(), name).host(repo.state.repo).unwrap();
        let (offline, honest) = (host("offline"), host("honest"));
        let peers = [offline.address, honest.address];
        drop(offline);
        serve(honest, repo.state.repo, repo);

        let error = fetch(network.path(), other.state.repo, &peers).await;
        let error = error.unwrap_err();
        assert!(error.contains("doesn't have this repo"), "{error}");
    }

    #[tokio::test]
    async fn gives_up_on_peers_that_are_offline_or_never_answer() {
        let network = network();
        let id = new_repo().state.repo;
        let offline = node(network.path(), "offline").host(id).unwrap().address;
        let start = Instant::now();
        let error = fetch(network.path(), id, &[offline]).await.unwrap_err();
        assert!(error.contains("couldn't reach anyone"), "{error}");
        assert!(start.elapsed() < WAITS.give_up);

        let silent = node(network.path(), "silent").host(id).unwrap();
        let error = fetch(network.path(), id, &[silent.address]).await;
        let error = error.unwrap_err();
        assert!(error.contains("couldn't reach anyone"), "{error}");
        assert!(start.elapsed() >= WAITS.give_up);
    }

    #[tokio::test]
    async fn an_attempt_that_is_stuck_doesnt_stop_later_ones() {
        let network = network();
        let repo = new_repo();
        let id = repo.state.repo;
        let mut host = node(network.path(), "alice").host(id).unwrap();
        let address = host.address;
        let source = repo.clone();
        tokio::spawn(async move {
            // Never answered, but kept open.
            let _stuck = host.connections.next().await;
            serve(host, id, source).await
        });
        assert_eq!(fetch(network.path(), id, &[address]).await, Ok(repo.state));
    }

    /// Never finishes the first attempt to connect.
    struct StuckAtFirst {
        network: Loopback,
        was_stuck: AtomicBool,
    }

    impl Transport for StuckAtFirst {
        type Stream = tokio::net::UnixStream;

        async fn connect(&self, peer: OnionAddress) -> io::Result<Self::Stream> {
            if !self.was_stuck.swap(true, Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            self.network.connect(peer).await
        }

        fn host(&self, repo: RepoId) -> io::Result<Host<Self::Stream>> {
            self.network.host(repo)
        }

        fn problem(&self) -> Option<String> {
            None
        }

        async fn network(&self) -> Network {
            self.network.network().await
        }

        fn circuit(&self, stream: &Self::Stream) -> Option<String> {
            self.network.circuit(stream)
        }
    }

    #[tokio::test]
    async fn finds_out_that_an_address_works_even_if_one_attempt_is_stuck() {
        let network = network();
        let transport = StuckAtFirst {
            network: node(network.path(), "alice"),
            was_stuck: AtomicBool::new(false),
        };
        let host = transport.host(new_repo().state.repo).unwrap();
        // Nothing ever says that it is reachable.
        let silent = watch::channel(false).1;
        let result = wait_until_reachable(&transport, host.address, silent, WAITS).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn blames_the_network_when_it_is_down() {
        let network = network();
        let id = new_repo().state.repo;
        let address = node(network.path(), "alice").host(id).unwrap().address;
        let missing = network.path().join("missing");
        let error = fetch(&missing, id, &[address]).await.unwrap_err();
        assert!(
            error.contains("can't connect to the test network"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_url_without_peers_gets_its_own_reason() {
        let network = network();
        let error = fetch(network.path(), new_repo().state.repo, &[]).await;
        assert!(error.unwrap_err().contains("'?peer='"));
    }

    /// Downloads both packs and returns what arrived, joined into packs.
    async fn get(
        network: &Path,
        repo: &Repo,
        peers: &[OnionAddress],
    ) -> (Result<Summary, String>, Vec<Vec<u8>>) {
        get_with(network, repo, peers, WAITS, |_| {}).await
    }

    async fn get_with(
        network: &Path,
        repo: &Repo,
        peers: &[OnionAddress],
        waits: Waits,
        show: impl Fn(Progress) + Send + Sync,
    ) -> (Result<Summary, String>, Vec<Vec<u8>>) {
        let url = RepoUrl {
            repo: repo.state.repo,
            peers: peers.to_vec(),
        };
        let (sender, mut pieces) = mpsc::channel(1);
        let node = node(network, "reader");
        let download = async {
            let packs = &repo.state.packs;
            let result = download(&node, &url, packs, waits, &sender, show).await;
            drop(sender);
            result
        };
        let collect = async {
            let mut packs = vec![Vec::new()];
            while let Some(piece) = pieces.recv().await {
                match piece {
                    Piece::Chunk(chunk) => packs.last_mut().unwrap().extend(chunk),
                    Piece::EndOfPack => packs.push(Vec::new()),
                }
            }
            packs
        };
        tokio::join!(download, collect)
    }

    fn total(packs: &[Vec<u8>]) -> u64 {
        packs.iter().map(|pack| pack.len() as u64).sum()
    }

    fn chunks(repo: &Repo) -> usize {
        let count = |pack: &Vec<u8>| pack.len().div_ceil(CHUNK_SIZE);
        repo.packs.iter().map(count).sum()
    }

    #[tokio::test]
    async fn downloads_every_pack_in_order() {
        let network = network();
        let repo = new_repo();
        let host = node(network.path(), "alice").host(repo.state.repo).unwrap();
        let address = host.address;
        serve(host, repo.state.repo, repo.clone());

        // An address that is listed twice is still one peer.
        let (result, packs) = get(network.path(), &repo, &[address, address]).await;
        let share = Share {
            peer: address,
            chunks: chunks(&repo),
            bytes: total(&repo.packs),
        };
        assert_eq!(result.unwrap().shares, [share]);
        assert!(packs[..2] == repo.packs && packs[2].is_empty());
    }

    /// Serves the same repo from two nodes, and downloads it from both.
    async fn get_from_two(first: &Repo, second: &Repo) -> (Result<Summary, String>, Vec<Vec<u8>>) {
        let network = network();
        let id = first.state.repo;
        let peers = [("alice", first), ("bob", second)].map(|(name, source)| {
            let host = node(network.path(), name).host(id).unwrap();
            let address = host.address;
            serve(host, id, source.clone());
            address
        });
        get(network.path(), first, &peers).await
    }

    #[tokio::test]
    async fn another_peer_continues_where_one_stopped() {
        let alice = Repo {
            fails_at: |index| index > 0,
            ..new_repo()
        };
        let bob = Repo {
            fails_at: |index| index == 0,
            ..alice.clone()
        };
        let (result, packs) = get_from_two(&alice, &bob).await;
        // Nothing was downloaded twice.
        let summary = result.unwrap();
        assert_eq!(summary.bytes(), total(&alice.packs));
        assert_eq!(summary.shares.len(), 2);
        assert!(packs[..2] == alice.packs);
    }

    #[tokio::test]
    async fn a_wrong_chunk_is_replaced_by_another_peers() {
        let liar = Repo {
            wrong: Some(1),
            ..new_repo()
        };
        let honest = Repo {
            wrong: None,
            fails_at: |index| index == 0,
            ..liar.clone()
        };
        let (result, packs) = get_from_two(&liar, &honest).await;
        assert_eq!(result.unwrap().shares.len(), 2);
        assert!(packs[..2] == liar.packs);

        // Without an honest peer, only what was right arrives.
        let (result, packs) = get_from_two(&liar, &liar).await;
        let error = result.unwrap_err();
        assert!(error.contains("a chunk doesn't match"), "{error}");
        assert!(packs == [&liar.packs[0][..CHUNK_SIZE]]);
    }

    #[tokio::test]
    async fn a_download_ends_when_its_only_peer_is_gone() {
        let alice = Repo {
            fails_at: |index| index > 0,
            ..new_repo()
        };
        let start = Instant::now();
        let (result, packs) = get_from_two(&alice, &alice).await;
        let error = result.unwrap_err();
        assert!(error.contains("couldn't reach anyone"), "{error}");
        assert!(packs == [&alice.packs[0][..CHUNK_SIZE]]);
        assert!(start.elapsed() < 2 * WAITS.give_up);
    }

    /// Gets stuck before the second chunk, but only once.
    #[derive(Clone)]
    struct Stuck {
        repo: Repo,
        was_stuck: std::sync::Arc<AtomicBool>,
    }

    impl Source for Stuck {
        fn records(&self) -> io::Result<Records> {
            self.repo.records()
        }

        fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
            self.repo.manifest(id)
        }

        fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            if index == 1 && !self.was_stuck.swap(true, Ordering::Relaxed) {
                // Lets the other tasks go on in the meantime.
                tokio::task::block_in_place(|| std::thread::sleep(3 * WAITS.stall));
            }
            self.repo.chunk(id, index)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_connection_that_is_stuck_is_replaced() {
        let network = network();
        let repo = new_repo();
        let host = node(network.path(), "alice").host(repo.state.repo).unwrap();
        let address = host.address;
        let source = Stuck {
            repo: repo.clone(),
            was_stuck: Default::default(),
        };
        serve(host, repo.state.repo, source.clone());
        let start = Instant::now();
        let (result, packs) = get(network.path(), &repo, &[address]).await;
        let took = start.elapsed();
        assert!(took >= WAITS.stall && took < 3 * WAITS.stall, "{took:?}");
        assert_eq!(result.unwrap().bytes(), total(&repo.packs));
        assert!(packs[..2] == repo.packs);
    }

    /// Takes this long to read each chunk.
    #[derive(Clone)]
    struct Slow {
        repo: Repo,
        takes: Duration,
    }

    impl Source for Slow {
        fn records(&self) -> io::Result<Records> {
            self.repo.records()
        }

        fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
            self.repo.manifest(id)
        }

        fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            tokio::task::block_in_place(|| std::thread::sleep(self.takes));
            self.repo.chunk(id, index)
        }
    }

    /// Has packs with this many chunks.
    fn large_repo(sizes: &[u8]) -> Repo {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let pack = |&size| vec![size; usize::from(size) * CHUNK_SIZE];
        new_repo_with(&alice, sizes.iter().map(pack).collect())
    }

    /// Serves each of these from its own node.
    fn serve_slowly(network: &Path, sources: [(&Repo, Duration); 2]) -> [OnionAddress; 2] {
        let mut names = ["alice", "bob"].into_iter();
        sources.map(|(repo, takes)| {
            let id = repo.state.repo;
            let host = node(network, names.next().unwrap()).host(id).unwrap();
            let address = host.address;
            let repo = repo.clone();
            serve(host, id, Slow { repo, takes });
            address
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_peers_send_different_chunks_at_once() {
        let network = network();
        let repo = large_repo(&[20, 1]);
        let takes = Duration::from_millis(20);
        let peers = serve_slowly(network.path(), [(&repo, takes), (&repo, takes)]);
        let shown = std::sync::Mutex::new(Vec::new());
        let show = |progress| shown.lock().unwrap().push(progress);
        let (result, packs) = get_with(network.path(), &repo, &peers, WAITS, show).await;
        assert!(packs[..2] == repo.packs);

        let summary = result.unwrap();
        for peer in peers {
            let share = summary.shares.iter().find(|share| share.peer == peer);
            assert!(share.unwrap().chunks >= 5, "{summary:?}");
        }
        // Nothing was downloaded twice.
        let sum: usize = summary.shares.iter().map(|share| share.chunks).sum();
        assert_eq!((sum, summary.bytes()), (21, total(&repo.packs)));

        let shown = shown.into_inner().unwrap();
        assert!(shown.iter().any(|progress| progress.peers == 2));
        assert!(shown.is_sorted_by_key(|progress| (progress.chunks, progress.bytes)));
        let last = shown.last().unwrap();
        assert_eq!((last.chunks, last.total), (21, Some(21)));
        assert_eq!(last.bytes, total(&repo.packs));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_slow_peer_holds_up_is_asked_of_another() {
        let network = network();
        let repo = large_repo(&[10]);
        let takes = [Duration::ZERO, Duration::from_secs(5)];
        let peers = serve_slowly(network.path(), takes.map(|takes| (&repo, takes)));
        // The slow one isn't lost.
        let waits = Waits {
            stall: Duration::from_secs(20),
            give_up: Duration::from_secs(30),
            ..WAITS
        };
        let start = Instant::now();
        let (result, packs) = get_with(network.path(), &repo, &peers, waits, |_| {}).await;
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(packs[..1] == repo.packs);
        let shares = result.unwrap().shares;
        assert_eq!(shares.len(), 1);
        assert_eq!((shares[0].peer, shares[0].chunks), (peers[0], 10));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_peer_that_lacks_a_pack_still_sends_the_others() {
        let network = network();
        let repo = large_repo(&[10, 11]);
        // The first pack is missing, so this can't be about luck with the order.
        let mut behind = repo.clone();
        behind.packs[0] = b"another".to_vec();
        let slow = Duration::from_millis(20);
        let sources = [(&repo, slow), (&behind, Duration::ZERO)];
        let peers = serve_slowly(network.path(), sources);
        let (result, packs) = get(network.path(), &repo, &peers).await;
        assert!(packs[..2] == repo.packs);
        let shares = result.unwrap().shares;
        assert!(
            shares.iter().any(|share| share.peer == peers[1]),
            "{shares:?}"
        );
    }

    type Change = fn(&mut Vec<u8>);

    /// Sends other chunks than it should.
    #[derive(Clone)]
    struct Liar {
        repo: Repo,
        change: Change,
    }

    impl Source for Liar {
        fn records(&self) -> io::Result<Records> {
            self.repo.records()
        }

        fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
            self.repo.manifest(id)
        }

        fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            let mut chunk = self.repo.chunk(id, index)?;
            chunk.iter_mut().for_each(self.change);
            Ok(chunk)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_peer_that_sends_bad_chunks_is_dropped_and_replaced() {
        let changes: [(Change, &str); 2] = [
            (|chunk| chunk[0] ^= 1, "a chunk doesn't match its manifest"),
            (
                |chunk| chunk.push(0),
                "it offered a chunk over the limit of 256 KiB, which was refused",
            ),
        ];
        for (change, reason) in changes {
            let network = network();
            let repo = large_repo(&[10, 3]);
            let id = repo.state.repo;
            let host = |name| node(network.path(), name).host(id).unwrap();
            let (liar, honest) = (host("liar"), host("honest"));
            let peers = [liar.address, honest.address];
            let source = Liar {
                repo: repo.clone(),
                change,
            };
            serve(liar, id, source);
            // It takes long enough that the other one gets asked too.
            let source = Slow {
                repo: repo.clone(),
                takes: Duration::from_millis(20),
            };
            serve(honest, id, source);

            let monitor = std::sync::Arc::new(Monitor::default());
            let transport = Monitored {
                transport: std::sync::Arc::new(node(network.path(), "reader")),
                monitor: monitor.clone(),
                repo: id,
                purpose: Purpose::Download,
            };
            let url = RepoUrl {
                repo: id,
                peers: peers.to_vec(),
            };
            let (sender, mut pieces) = mpsc::channel(100);
            let packs = &repo.state.packs;
            let result = download(&transport, &url, packs, WAITS, &sender, |_| {}).await;
            drop(sender);
            // Everything is right, and comes from the honest one.
            let shares = result.unwrap().shares;
            assert_eq!(shares.len(), 1, "{shares:?}");
            assert_eq!((shares[0].peer, shares[0].chunks), (peers[1], 13));
            let mut received = Vec::new();
            while let Some(piece) = pieces.recv().await {
                if let Piece::Chunk(chunk) = piece {
                    received.extend(chunk);
                }
            }
            assert!(received == repo.packs.concat());

            let activity = monitor.activity();
            let [problem] = &activity.problems[..] else {
                panic!("{activity:?}")
            };
            assert_eq!(problem.peer, Some(peers[0]));
            assert_eq!(problem.reason, reason);
        }
    }

    #[tokio::test]
    async fn a_download_stops_when_nobody_wants_it_any_more() {
        let network = network();
        let repo = new_repo();
        let host = node(network.path(), "alice").host(repo.state.repo).unwrap();
        let url = RepoUrl {
            repo: repo.state.repo,
            peers: vec![host.address],
        };
        serve(host, repo.state.repo, repo.clone());
        let (sender, pieces) = mpsc::channel(1);
        drop(pieces);
        let node = node(network.path(), "reader");
        let packs = &repo.state.packs;
        let result = download(&node, &url, packs, WAITS, &sender, |_| {}).await;
        assert!(result.unwrap_err().contains("cancelled"));
    }

    /// Gets the state from these peers, and returns what a monitor saw.
    async fn watch(network: &Path, repo: RepoId, peers: &[OnionAddress]) -> Activity {
        let monitor = std::sync::Arc::new(Monitor::default());
        let transport = Monitored {
            transport: std::sync::Arc::new(node(network, "reader")),
            monitor: monitor.clone(),
            repo,
            purpose: Purpose::GetState,
        };
        let peers = peers.to_vec();
        let _ = fetch_records(&transport, &RepoUrl { repo, peers }, WAITS).await;
        monitor.activity()
    }

    #[tokio::test]
    async fn a_monitor_sees_which_peer_was_dropped_and_why() {
        let network = network();
        let (repo, other) = (new_repo(), new_repo());
        let id = repo.state.repo;
        let mut forged = repo.clone();
        forged.records.state[0] ^= 1;
        let start = std::time::SystemTime::now();
        for (name, source, reason) in [
            ("forger", forged, "the state isn't a valid one"),
            ("liar", other, "the genesis record doesn't match"),
        ] {
            let host = node(network.path(), name).host(id).unwrap();
            let address = host.address;
            serve(host, id, source);
            let activity = watch(network.path(), id, &[address]).await;
            let [problem] = &activity.problems[..] else {
                panic!("{activity:?}")
            };
            assert_eq!((problem.repo, problem.peer), (id, Some(address)));
            assert!(problem.reason.contains(reason), "{}", problem.reason);
            assert!(problem.time >= start);
            let [circuit] = &activity.circuits[..] else {
                panic!("{activity:?}")
            };
            assert_eq!((circuit.repo, circuit.purpose), (id, Purpose::GetState));
            assert!(circuit.closed.is_some());
            assert_eq!(activity.peers, []);
        }

        // Without a wrong answer, nobody in particular is to blame.
        let offline = node(network.path(), "offline").host(id).unwrap().address;
        let activity = watch(network.path(), id, &[offline]).await;
        assert_eq!(activity.problems.len(), 1);
        assert_eq!(activity.problems[0].peer, None);
        assert_eq!(activity.circuits, []);
    }

    /// Knows other peers, in addition to what is in the repo.
    #[derive(Clone)]
    struct Naming {
        repo: Repo,
        peers: Vec<String>,
        announced: std::sync::Arc<std::sync::Mutex<Vec<OnionAddress>>>,
    }

    impl Naming {
        fn new(repo: &Repo, peers: &[&str]) -> Self {
            Self {
                repo: repo.clone(),
                peers: peers.iter().map(|&peer| peer.to_owned()).collect(),
                announced: Default::default(),
            }
        }
    }

    impl Source for Naming {
        fn records(&self) -> io::Result<Records> {
            self.repo.records()
        }

        fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
            self.repo.manifest(id)
        }

        fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            self.repo.chunk(id, index)
        }

        fn peers(&self) -> Vec<String> {
            self.peers.clone()
        }

        fn announced(&self, peer: OnionAddress) {
            self.announced.lock().unwrap().push(peer);
        }
    }

    #[tokio::test]
    async fn everyone_who_answers_is_asked_for_more_peers() {
        let network = network();
        let repo = new_repo();
        let id = repo.state.repo;
        let known = OnionAddress::from_public_key([7; 32]);
        let named = known.to_string();
        let mut addresses = Vec::new();
        for (name, source) in [
            ("alice", Naming::new(&repo, &[&named])),
            ("bad", Naming::new(&repo, &[&named, "192.0.2.1:9418"])),
            ("liar", Naming::new(&new_repo(), &[&named])),
        ] {
            let host = node(network.path(), name).host(id).unwrap();
            addresses.push(host.address);
            serve(host, id, source);
        }
        let url = RepoUrl {
            repo: id,
            peers: addresses.clone(),
        };
        let fetched = fetch_records(&node(network.path(), "reader"), &url, WAITS).await;
        let mut fetched = fetched.unwrap();
        assert_eq!(fetched.state, repo.state);
        // Nobody is taken for a peer because someone with the wrong records says so.
        assert_eq!(fetched.others, [known]);
        fetched.answered.sort_by_key(|peer| peer.to_string());
        let mut expected = addresses[..2].to_vec();
        expected.sort_by_key(|peer| peer.to_string());
        assert_eq!(fetched.answered, expected);

        // The IP address is reported, but the records are still good.
        let bad = addresses[1];
        let problems = watch(network.path(), id, &[bad]).await.problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].peer, Some(bad));
        assert!(problems[0].reason.contains("isn't an onion address"));
    }

    #[tokio::test]
    async fn a_bad_peer_that_is_too_slow_is_noticed_only_without_a_faster_one() {
        let network = network();
        let repo = new_repo();
        let id = repo.state.repo;
        let good = node(network.path(), "good").host(id).unwrap();
        let bad = node(network.path(), "bad").host(id).unwrap();
        let peers = [good.address, bad.address];
        serve(good, id, Naming::new(&repo, &[]));
        let source = Naming::new(&repo, &["192.0.2.1:9418"]);
        tokio::spawn(async move {
            // The others get only `slow` after the first answer.
            sleep(2 * WAITS.slow).await;
            serve(bad, id, source);
        });
        // Nothing is lost by that, because the good one has everything.
        let problems = watch(network.path(), id, &peers).await.problems;
        assert_eq!(problems, []);
        let problems = watch(network.path(), id, &peers[1..]).await.problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].peer, Some(peers[1]));
    }

    #[tokio::test]
    async fn a_node_can_announce_itself_when_it_looks_for_peers() {
        let network = network();
        let repo = new_repo();
        let id = repo.state.repo;
        let (known, own) = ([7; 32], [8; 32]);
        let [known, own] = [known, own].map(OnionAddress::from_public_key);
        let host = node(network.path(), "alice").host(id).unwrap();
        let alice = host.address;
        let source = Naming::new(&repo, &[&known.to_string()]);
        let announced = source.announced.clone();
        serve(host, id, source);
        let reader = node(network.path(), "reader");
        for own in [None, Some(own)] {
            let found = find_peers(&reader, alice, id, own, WAITS).await;
            assert_eq!(found.unwrap().unwrap(), [known]);
            assert_eq!(*announced.lock().unwrap(), Vec::from_iter(own));
        }
        let other = new_repo().state.repo;
        let found = find_peers(&reader, alice, other, Some(own), WAITS).await;
        assert!(matches!(found, Some(Err(Error::UnknownRepo))), "{found:?}");
        assert_eq!(announced.lock().unwrap().len(), 1);
        let offline = node(network.path(), "offline").host(id).unwrap().address;
        let found = find_peers(&reader, offline, id, None, WAITS).await;
        assert!(found.is_none());
    }

    /// What a peer does with offers. It has the old state at first.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Taker {
        Takes,
        /// It fails the first time.
        TakesLater,
        Declines,
        OnlyClaimsTo,
        /// It can't be reached any more once it has accepted.
        Vanishes,
    }

    fn gift(repo: &Repo) -> Gift {
        Gift::State(repo.state.clone(), repo.records.clone())
    }

    /// Offers `new` to someone who has `old`. Returns what came of it, how often it was
    /// offered, and what arrived.
    async fn give_to(taker: Taker, old: &Repo, new: &Repo) -> (Given, usize, Vec<u8>) {
        let network = network();
        let id = new.state.repo;
        let mut host = node(network.path(), "bob").host(id).unwrap();
        let bob = host.address;
        let (mut current, packs) = (old.clone(), new.state.packs.clone());
        let (sender, mut pieces) = mpsc::channel(100);
        let offers = std::sync::Arc::new(AtomicUsize::new(0));
        let count = offers.clone();
        tokio::spawn(async move {
            while let Some(mut stream) = host.connections.next().await {
                let Ok(Some(_)) = protocol::serve(&mut stream, id, &current).await else {
                    continue;
                };
                let earlier = count.fetch_add(1, Ordering::Relaxed);
                let accepts = taker != Taker::Declines;
                let answered = protocol::answer_offer(&mut stream, accepts).await;
                answered.unwrap();
                if taker == Taker::Vanishes {
                    break;
                }
                if taker == Taker::Takes || (taker == Taker::TakesLater && earlier > 0) {
                    let records = protocol::request_records(&mut stream, id).await;
                    (current.records, current.state) = records.unwrap();
                    let received = receive_packs(&mut stream, &packs, WAITS, &sender).await;
                    received.unwrap();
                }
            }
        });
        let alice = node(network.path(), "alice");
        let given = give(&alice, bob, &gift(new), new, WAITS).await;
        let mut received = Vec::new();
        while let Ok(piece) = pieces.try_recv() {
            if let Piece::Chunk(chunk) = piece {
                received.extend(chunk);
            }
        }
        (given, offers.load(Ordering::Relaxed), received)
    }

    #[tokio::test]
    async fn an_update_counts_as_given_only_once_the_peer_offers_it_to_others() {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let old = new_repo_of(&alice);
        let new = next(&old, &alice);
        let all = new.packs.concat();
        for (taker, expected) in [
            (Taker::Takes, (Given::Has, 1, all.clone())),
            (Taker::TakesLater, (Given::Has, 2, all)),
            (Taker::Declines, (Given::Refused, 1, Vec::new())),
            (
                Taker::OnlyClaimsTo,
                (Given::Refused, MAX_OFFERS, Vec::new()),
            ),
            (Taker::Vanishes, (Given::Refused, 1, Vec::new())),
        ] {
            let given = give_to(taker, &old, &new).await;
            assert!(given == expected, "{taker:?}: {:?} {}", given.0, given.1);
        }
        // It may have got it from someone else.
        let given = give_to(Taker::Declines, &new, &new).await;
        assert!(given == (Given::Has, 1, Vec::new()));
    }

    #[tokio::test]
    async fn an_update_isnt_given_to_a_peer_that_is_offline() {
        let network = network();
        let repo = new_repo();
        let id = repo.state.repo;
        let offline = node(network.path(), "bob").host(id).unwrap().address;
        let alice = node(network.path(), "alice");
        let start = Instant::now();
        let given = give(&alice, offline, &gift(&repo), &repo, WAITS).await;
        assert_eq!(given, Given::Failed);
        assert!(start.elapsed() < WAITS.give_up);

        // Someone who has only another repo can't take it either.
        let other = new_repo();
        let host = node(network.path(), "carol")
            .host(other.state.repo)
            .unwrap();
        let carol = host.address;
        serve(host, other.state.repo, other.clone());
        let given = give(&alice, carol, &gift(&repo), &repo, WAITS).await;
        assert_eq!(given, Given::Failed);
    }

    #[tokio::test]
    async fn a_peer_that_is_only_behind_isnt_reported() {
        let network = network();
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let new = new_repo_of(&alice);
        let id = new.state.repo;
        let mut behind = new.clone();
        behind.packs.pop();
        let monitor = std::sync::Arc::new(Monitor::default());
        let transport = Monitored {
            transport: std::sync::Arc::new(node(network.path(), "reader")),
            monitor: monitor.clone(),
            repo: id,
            purpose: Purpose::Download,
        };
        let mut peers = Vec::new();
        for (name, source) in [("behind", &behind), ("alice", &new)] {
            let host = node(network.path(), name).host(id).unwrap();
            peers.push(host.address);
            serve(host, id, source.clone());
            // At first, only the one that is behind is there.
            let url = RepoUrl {
                repo: id,
                peers: peers.clone(),
            };
            let (sender, mut pieces) = mpsc::channel(100);
            let packs = &new.state.packs;
            let result = download(&transport, &url, packs, WAITS, &sender, |_| {}).await;
            pieces.close();
            assert_eq!(result.is_ok(), name == "alice", "{result:?}");
            let problems = monitor.activity().problems;
            // This is only about the download that failed, not about the peer.
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].peer, None);
        }
    }

    #[test]
    fn commands_end_within_three_minutes() {
        let waits = Waits::default();
        assert!(waits.stall < waits.give_up);
        assert!(waits.retry < waits.give_up);
        assert!(waits.slow < waits.retry);
        assert!(waits.give_up < Duration::from_secs(170));
    }

    /// Has some patches, and gets what it is offered.
    #[derive(Clone)]
    struct Patches(Repo, Vec<PatchId>);

    impl Source for Patches {
        fn records(&self) -> io::Result<Records> {
            self.0.records()
        }

        fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
            self.0.manifest(id)
        }

        fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            self.0.chunk(id, index)
        }

        fn patches(&self) -> io::Result<Vec<PatchId>> {
            Ok(self.1.clone())
        }
    }

    #[tokio::test]
    async fn a_patch_counts_as_given_once_the_peer_lists_it() {
        let repo = new_repo();
        let id = repo.state.repo;
        let [patch, other] = ["ab", "cd"].map(|x| PatchId::parse(&x.repeat(32)).unwrap());
        // The peer accepts and then has it, or never has it, or already had it.
        for (accepts, before, after, expected) in [
            (true, vec![other], vec![other, patch], (Given::Has, 1)),
            (true, vec![other], vec![other], (Given::Refused, MAX_OFFERS)),
            (false, vec![patch], vec![patch], (Given::Has, 1)),
            (false, vec![other], vec![other], (Given::Refused, 1)),
        ] {
            let network = network();
            let mut host = node(network.path(), "bob").host(id).unwrap();
            let (bob, source) = (host.address, repo.clone());
            let offers = Arc::new(AtomicUsize::new(0));
            let count = offers.clone();
            tokio::spawn(async move {
                let mut patches = before;
                while let Some(mut stream) = host.connections.next().await {
                    let peer = Patches(source.clone(), patches.clone());
                    let served = protocol::serve(&mut stream, id, &peer).await;
                    if let Ok(Some(offered)) = served {
                        assert_eq!(offered, Offered::Patch(patch));
                        count.fetch_add(1, Ordering::Relaxed);
                        protocol::answer_offer(&mut stream, accepts).await.unwrap();
                        if accepts {
                            patches = after.clone();
                        }
                    }
                }
            });
            let alice = node(network.path(), "alice");
            let gift = Gift::Patch(id, patch);
            let given = give(&alice, bob, &gift, &repo, WAITS).await;
            assert_eq!((given, offers.load(Ordering::Relaxed)), expected);
        }
    }

    #[tokio::test]
    async fn asks_a_peer_which_patches_it_has() {
        let (network, repo) = (network(), new_repo());
        let id = repo.state.repo;
        let patches = vec![PatchId::parse(&"ab".repeat(32)).unwrap()];
        let host = node(network.path(), "bob").host(id).unwrap();
        let bob = host.address;
        let alice = node(network.path(), "alice");
        let silent = node(network.path(), "silent").host(id).unwrap();
        serve(host, id, Patches(repo, patches.clone()));
        let (_, found) = find_patches(&alice, bob, id, WAITS).await.unwrap().unwrap();
        assert_eq!(found, patches);

        let other = new_repo().state.repo;
        let refused = find_patches(&alice, bob, other, WAITS).await;
        assert!(matches!(refused, Some(Err(_))));
        let start = Instant::now();
        let silent = find_patches(&alice, silent.address, id, WAITS).await;
        assert!(!matches!(silent, Some(Ok(_))));
        assert!(start.elapsed() < 2 * WAITS.give_up);
    }
}
