//! Gets a repo from the peers that have it.

use std::collections::HashSet;
use std::pin::pin;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{RepoId, State};
use gittorrent_core::url::RepoUrl;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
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

/// Asks every peer in the URL at once, and returns the first genuine state.
/// If there is none, it returns the reason to tell the user.
pub async fn fetch_state(
    transport: &impl Transport,
    url: &RepoUrl,
    waits: Waits,
) -> Result<State, String> {
    let mut peers = Peers::new(url)?;
    let give_up = Instant::now() + waits.give_up;
    let (_, _, state) = peers
        .ask(transport, waits, give_up, &WantedState(url.repo))
        .await?;
    Ok(state)
}

/// Something to ask peers for.
trait Wanted: Sync {
    type Answer: Send;

    fn ask<S>(&self, stream: &mut S) -> impl Future<Output = Result<Self::Answer, Error>> + Send
    where
        S: AsyncRead + AsyncWrite + Send + Unpin;
}

struct WantedState(RepoId);

impl Wanted for WantedState {
    type Answer = State;

    async fn ask<S>(&self, stream: &mut S) -> Result<State, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        protocol::request_state(stream, self.0).await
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
                self.peers.drop(peer, &error);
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

    fn drop(&mut self, peer: OnionAddress, error: &Error) {
        self.addresses.retain(|&address| address != peer);
        self.reason = Some(format!("couldn't get this repo from a peer: {error}"));
    }

    /// Connects to every peer at once, and returns the first good answer with the
    /// connection that it came from. If there is none until `give_up`, it returns
    /// the reason to tell the user.
    async fn ask<T: Transport, W: Wanted>(
        &mut self,
        transport: &T,
        waits: Waits,
        give_up: Instant,
        wanted: &W,
    ) -> Result<(OnionAddress, T::Stream, W::Answer), String> {
        let mut asking: FuturesUnordered<_> = self
            .addresses
            .iter()
            .map(|&peer| async move { (peer, ask(transport, peer, waits, wanted).await) })
            .collect();
        while let Ok(Some((peer, result))) = timeout_at(give_up, asking.next()).await {
            match result {
                Some(Ok((stream, answer))) => return Ok((peer, stream, answer)),
                Some(Err(error)) => self.drop(peer, &error),
                None => {}
            }
        }
        // A wrong answer says more than the lack of one.
        Err(self
            .reason
            .take()
            .or_else(|| transport.problem())
            .unwrap_or_else(|| "couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later".to_owned()))
    }
}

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
    use gittorrent_core::records::{Genesis, Records};
    use tempfile::TempDir;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::loopback::Loopback;
    use crate::protocol::Source;
    use crate::transport::Host;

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
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(&alice).unwrap();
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
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: ids.collect(),
        };
        let records = Records {
            genesis: genesis.encode(),
            state: state.sign(&alice),
        };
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
        fetch_state(&node(network, "reader"), &url, WAITS).await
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

    #[test]
    fn commands_end_within_three_minutes() {
        let waits = Waits::default();
        assert!(waits.stall < waits.give_up);
        assert!(waits.retry < waits.give_up);
        assert!(waits.slow < waits.retry);
        assert!(waits.give_up < Duration::from_secs(170));
    }
}
