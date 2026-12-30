//! Gets a repo from the peers that have it.

use std::collections::HashSet;
use std::pin::pin;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Records, RepoId, State};
use gittorrent_core::url::RepoUrl;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::protocol::{self, Error};
use crate::transport::Transport;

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

/// Asks every peer in the URL at once, and returns the genuine records with the
/// highest state number, along with that state. Once one peer has answered, the
/// others have only `waits.slow` left, since they may be offline. If there are no
/// genuine records, it returns the reason to tell the user.
pub async fn fetch_records(
    transport: &impl Transport,
    url: &RepoUrl,
    waits: Waits,
) -> Result<(Records, State), String> {
    let mut peers = Peers::new(url)?;
    let wanted = WantedRecords(url.repo);
    let mut asking = peers.start_asking(transport, waits, &wanted);
    let mut until = Instant::now() + waits.give_up;
    let mut newest: Option<(Records, State)> = None;
    while let Ok(Some((peer, result))) = timeout_at(until, asking.next()).await {
        match result {
            Some(Ok((_, answer))) => {
                let is_newer = |(_, newest): &(Records, State)| answer.1.number > newest.number;
                if newest.is_none() {
                    until = until.min(Instant::now() + waits.slow);
                }
                if newest.as_ref().is_none_or(is_newer) {
                    newest = Some(answer);
                }
            }
            Some(Err(error)) => peers.drop(transport, peer, &error),
            None => {}
        }
    }
    newest.ok_or_else(|| peers.why_nobody_answered(transport))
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

struct WantedRecords(RepoId);

impl Wanted for WantedRecords {
    type Answer = (Records, State);

    async fn ask<S>(&self, stream: &mut S) -> Result<(Records, State), Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        protocol::request_records(stream, self.0).await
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

/// One chunk, while asking for those after it too.
struct WantedChunk<'a> {
    pack: PackId,
    manifest: &'a Manifest,
    index: usize,
    /// Whether this connection is already bringing it.
    is_coming: bool,
}

impl Wanted for WantedChunk<'_> {
    type Answer = Vec<u8>;

    async fn ask<S>(&self, stream: &mut S) -> Result<Vec<u8>, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        if !self.is_coming {
            protocol::request_chunks(stream, self.pack, self.index).await?;
        }
        protocol::receive_chunk(stream, self.manifest, self.index).await
    }
}

/// What a download consists of, in this order for each pack.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Piece {
    /// The next part of the pack. It has been checked.
    Chunk(Vec<u8>),
    EndOfPack,
}

/// How much was downloaded.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub bytes: u64,
    /// How many peers it came from.
    pub peers: usize,
}

/// Downloads packs from the peers in the URL, and sends what arrives to `pieces`.
/// If one peer fails partway, the others or a new connection continue there.
pub async fn download(
    transport: &impl Transport,
    url: &RepoUrl,
    packs: &[PackId],
    waits: Waits,
    pieces: &mpsc::Sender<Piece>,
) -> Result<Summary, String> {
    let mut download = Download {
        transport,
        waits,
        peers: Peers::new(url)?,
        connection: None,
        last_progress: Instant::now(),
    };
    let mut bytes = 0;
    let mut sources = HashSet::new();
    for &pack in packs {
        let manifest = download.ask(&WantedManifest(pack)).await?;
        for index in 0..manifest.len() {
            let mut wanted = WantedChunk {
                pack,
                manifest: &manifest,
                index,
                is_coming: index > 0,
            };
            let mut chunk = None;
            if wanted.is_coming {
                chunk = download.ask_same_peer(&wanted).await;
                wanted.is_coming = false;
            }
            let chunk = match chunk {
                Some(chunk) => chunk,
                None => download.ask(&wanted).await?,
            };
            bytes += chunk.len() as u64;
            sources.extend(download.connection.as_ref().map(|(peer, _)| *peer));
            download.deliver(Piece::Chunk(chunk), pieces).await?;
        }
        download.deliver(Piece::EndOfPack, pieces).await?;
    }
    Ok(Summary {
        bytes,
        peers: sources.len(),
    })
}

struct Download<'a, T: Transport> {
    transport: &'a T,
    waits: Waits,
    peers: Peers,
    /// The peer that answered last, and the connection to it.
    connection: Option<(OnionAddress, T::Stream)>,
    last_progress: Instant,
}

impl<T: Transport> Download<'_, T> {
    /// Asks the peer that answered last, or all of them if that fails.
    async fn ask<W: Wanted>(&mut self, wanted: &W) -> Result<W::Answer, String> {
        if let Some(answer) = self.ask_same_peer(wanted).await {
            return Ok(answer);
        }
        let give_up = self.last_progress + self.waits.give_up;
        let (peer, stream, answer) = self
            .peers
            .ask(self.transport, self.waits, give_up, wanted)
            .await?;
        self.connection = Some((peer, stream));
        Ok(answer)
    }

    /// Asks over the open connection, and closes it if that fails.
    async fn ask_same_peer<W: Wanted>(&mut self, wanted: &W) -> Option<W::Answer> {
        let (peer, mut stream) = self.connection.take()?;
        match timeout(self.waits.stall, wanted.ask(&mut stream)).await {
            Ok(Ok(answer)) => {
                self.connection = Some((peer, stream));
                Some(answer)
            }
            Ok(Err(Error::Connection(_))) | Err(_) => None,
            Ok(Err(error)) => {
                self.peers.drop(self.transport, peer, &error);
                None
            }
        }
    }

    async fn deliver(&mut self, piece: Piece, to: &mpsc::Sender<Piece>) -> Result<(), String> {
        let sent = to.send(piece).await;
        // Whoever gets the pieces may take a while, which isn't a peer's fault.
        self.last_progress = Instant::now();
        sent.map_err(|_| "the download was cancelled".to_owned())
    }
}

/// Those who may have the repo.
struct Peers {
    /// Without those that gave a wrong answer.
    addresses: Vec<OnionAddress>,
    /// What was wrong with the last wrong answer.
    reason: Option<String>,
}

impl Peers {
    fn new(url: &RepoUrl) -> Result<Self, String> {
        if url.peers.is_empty() {
            return Err("the URL doesn't say where to find this repo. Ask whoever shared it for the complete URL, which contains '?peer='".to_owned());
        }
        Ok(Self {
            addresses: url.peers.clone(),
            reason: None,
        })
    }

    fn drop(&mut self, transport: &impl Transport, peer: OnionAddress, error: &Error) {
        transport.report(Some(peer), &error.to_string());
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

    /// Asks every peer, and returns the first good answer with the
    /// connection that it came from. If there is none until `give_up`, it returns
    /// the reason to tell the user.
    async fn ask<T: Transport, W: Wanted>(
        &mut self,
        transport: &T,
        waits: Waits,
        give_up: Instant,
        wanted: &W,
    ) -> Result<(OnionAddress, T::Stream, W::Answer), String> {
        let mut asking = self.start_asking(transport, waits, wanted);
        while let Ok(Some((peer, result))) = timeout_at(give_up, asking.next()).await {
            match result {
                Some(Ok((stream, answer))) => return Ok((peer, stream, answer)),
                Some(Err(error)) => self.drop(transport, peer, &error),
                None => {}
            }
        }
        Err(self.why_nobody_answered(transport))
    }

    /// The reason to tell the user when no peer gave a good answer.
    fn why_nobody_answered(&mut self, transport: &impl Transport) -> String {
        // A wrong answer says more than the lack of one, and was reported.
        if let Some(reason) = self.reason.take() {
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use gittorrent_core::chunks::CHUNK_SIZE;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;
    use tempfile::TempDir;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::loopback::Loopback;
    use crate::monitor::{Activity, Monitor, Monitored, Purpose};
    use crate::protocol::Source;
    use crate::transport::{Host, Network};

    const WAITS: Waits = Waits {
        retry: Duration::from_millis(500),
        pause: Duration::from_millis(10),
        slow: Duration::from_millis(50),
        stall: Duration::from_millis(200),
        give_up: Duration::from_secs(1),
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
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let numbers = (0u32..).flat_map(u32::to_le_bytes);
        let packs = vec![
            numbers.take(2 * CHUNK_SIZE + 10).collect(),
            b"second".to_vec(),
        ];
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
        fetched.map(|(_, state)| state)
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
        let url = RepoUrl {
            repo: repo.state.repo,
            peers: peers.to_vec(),
        };
        let (sender, mut pieces) = mpsc::channel(1);
        let node = node(network, "reader");
        let download = async {
            let result = download(&node, &url, &repo.state.packs, WAITS, &sender).await;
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

    #[tokio::test]
    async fn downloads_every_pack_in_order() {
        let network = network();
        let repo = new_repo();
        let host = node(network.path(), "alice").host(repo.state.repo).unwrap();
        let address = host.address;
        serve(host, repo.state.repo, repo.clone());

        // An address that is listed twice is still one peer.
        let (result, packs) = get(network.path(), &repo, &[address, address]).await;
        let summary = Summary {
            bytes: total(&repo.packs),
            peers: 1,
        };
        assert_eq!(result, Ok(summary));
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
        let summary = Summary {
            bytes: total(&alice.packs),
            peers: 2,
        };
        assert_eq!(result, Ok(summary));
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
        assert_eq!(result.unwrap().peers, 2);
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
        assert_eq!(result.unwrap().bytes, total(&repo.packs));
        assert!(packs[..2] == repo.packs);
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
        let result = download(&node, &url, &repo.state.packs, WAITS, &sender).await;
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

    #[test]
    fn commands_end_within_three_minutes() {
        let waits = Waits::default();
        assert!(waits.stall < waits.give_up);
        assert!(waits.retry < waits.give_up);
        assert!(waits.slow < waits.retry);
        assert!(waits.give_up < Duration::from_secs(170));
    }
}
