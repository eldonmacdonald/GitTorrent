//! Downloads packs from several peers at once. Each peer is asked for different
//! chunks, and whatever one of them fails to send is asked of another.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::url::RepoUrl;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant, sleep, sleep_until};

use super::{Peers, Waits, WantedManifest, ask, in_time};
use crate::protocol::{self, Error};
use crate::transport::Transport;

/// How much one peer is asked for before it has answered. Without this, nothing would
/// arrive during each round trip through Tor. With too much, others have to wait for a
/// slow peer.
const MAX_CHUNKS_ASKED: usize = 4;
const MAX_MANIFESTS_ASKED: usize = 16;

/// How many chunks can be kept until the ones before them arrive, which is 16 MB.
const MAX_CHUNKS_AHEAD: usize = 64;

/// What a download consists of, in this order for each pack.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Piece {
    /// The next part of the pack. It has been checked.
    Chunk(Vec<u8>),
    EndOfPack,
}

/// What one peer sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub peer: OnionAddress,
    pub chunks: usize,
    pub bytes: u64,
}

/// How much was downloaded.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// Only has peers that sent something. The one that sent most comes first.
    pub shares: Vec<Share>,
}

impl Summary {
    pub fn bytes(&self) -> u64 {
        self.shares.iter().map(|share| share.bytes).sum()
    }
}

/// How far a download has come.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// How many chunks have arrived, and how large those are.
    pub chunks: usize,
    pub bytes: u64,
    /// How many chunks there are, once that is known.
    pub total: Option<usize>,
    /// How many peers are sending chunks now.
    pub peers: usize,
}

/// Downloads packs from all peers in the URL at once, and sends them to `pieces` in
/// order. If a peer fails partway, the others or a new connection continue there.
pub async fn download(
    transport: &impl Transport,
    url: &RepoUrl,
    packs: &[PackId],
    waits: Waits,
    pieces: &mpsc::Sender<Piece>,
    show: impl Fn(Progress) + Send + Sync,
) -> Result<Summary, String> {
    let peers = Peers::new(url)?;
    let mut addresses = Vec::new();
    for &peer in &peers.addresses {
        if !addresses.contains(&peer) {
            addresses.push(peer);
        }
    }
    let download = Download {
        transport,
        waits,
        peers: Mutex::new(peers),
        board: watch::Sender::new(Board::new(packs, &addresses)),
    };
    let working = async {
        let workers = (0..addresses.len()).map(|worker| download.work(worker));
        let mut workers: FuturesUnordered<_> = workers.collect();
        while workers.next().await.is_some() {}
        // `deliver` notices that nobody is left.
        std::future::pending().await
    };
    tokio::select! {
        result = download.deliver(pieces, show) => result,
        () = working => unreachable!("it never ends"),
    }
}

/// Gets packs over a connection whose other side offered them, and sends what arrives to
/// `pieces`.
pub async fn receive_packs<S>(
    stream: &mut S,
    packs: &[PackId],
    waits: Waits,
    pieces: &mpsc::Sender<Piece>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Send + Unpin,
{
    let cancelled = |_| Error::Connection(std::io::Error::other(CANCELLED));
    for &pack in packs {
        let manifest = in_time(waits, protocol::request_manifest(stream, pack)).await?;
        let mut asked = 0;
        for index in 0..manifest.len() {
            while asked < manifest.len().min(index + MAX_CHUNKS_ASKED) {
                in_time(waits, protocol::ask_for_chunk(stream, pack, asked)).await?;
                asked += 1;
            }
            let chunk = protocol::receive_chunk(stream, &manifest, index);
            let chunk = in_time(waits, chunk).await?;
            pieces.send(Piece::Chunk(chunk)).await.map_err(cancelled)?;
        }
        pieces.send(Piece::EndOfPack).await.map_err(cancelled)?;
    }
    Ok(())
}

const CANCELLED: &str = "the download was cancelled";

/// Something to ask a peer for. The numbers are positions, not IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Item {
    Manifest(usize),
    Chunk { pack: usize, index: usize },
}

impl Item {
    fn pack(self) -> usize {
        match self {
            Self::Manifest(pack) | Self::Chunk { pack, .. } => pack,
        }
    }
}

/// Who was asked for an item that hasn't arrived.
struct Claim {
    workers: Vec<usize>,
    /// When the last of them was asked.
    since: Instant,
}

struct Pack {
    id: PackId,
    manifest: Option<Arc<Manifest>>,
    /// Has as many as the manifest. They are here from when they arrive until they are
    /// delivered.
    chunks: Vec<Option<Vec<u8>>>,
}

/// Each worker gets what one peer sends.
struct Worker {
    share: Share,
    is_connected: bool,
    /// When its last chunk arrived over the connection that is open now.
    last_chunk: Option<Instant>,
}

/// What the workers have to do, and what they have done.
struct Board {
    packs: Vec<Pack>,
    /// How much was delivered: all packs before this one, and this many of its chunks.
    delivered: (usize, usize),
    claims: HashMap<Item, Claim>,
    workers: Vec<Worker>,
    /// Those that haven't stopped.
    working: HashSet<usize>,
    /// Those that couldn't reach their peer for a while. They still try.
    unreachable: HashSet<usize>,
    last_progress: Instant,
}

impl Board {
    fn new(packs: &[PackId], peers: &[OnionAddress]) -> Self {
        let pack = |&id| Pack {
            id,
            manifest: None,
            chunks: Vec::new(),
        };
        let worker = |&peer| Worker {
            share: Share {
                peer,
                chunks: 0,
                bytes: 0,
            },
            is_connected: false,
            last_chunk: None,
        };
        Self {
            packs: packs.iter().map(pack).collect(),
            delivered: (0, 0),
            claims: HashMap::new(),
            workers: peers.iter().map(worker).collect(),
            working: (0..peers.len()).collect(),
            unreachable: HashSet::new(),
            last_progress: Instant::now(),
        }
    }

    fn is_missing(&self, item: Item) -> bool {
        match item {
            Item::Manifest(pack) => self.packs[pack].manifest.is_none(),
            Item::Chunk { pack, index } => {
                (pack, index) >= self.delivered && self.packs[pack].chunks[index].is_none()
            }
        }
    }

    /// The first pack that isn't complete, and that a peer has.
    fn first_missing(&self, lacks: &HashSet<usize>) -> Option<usize> {
        let mut left = self.delivered.0..self.packs.len();
        left.find(|&pack| {
            let state = &self.packs[pack];
            let is_missing = |index| self.is_missing(Item::Chunk { pack, index });
            let is_incomplete = state.manifest.is_none() || (0..state.chunks.len()).any(is_missing);
            is_incomplete && !lacks.contains(&pack)
        })
    }

    /// Finds the next thing to ask a worker's peer for. If all of it was asked of others,
    /// that is something for which they already took `slow`.
    fn claim(
        &mut self,
        worker: usize,
        asked: &VecDeque<Item>,
        lacks: &HashSet<usize>,
        slow: Duration,
    ) -> Option<Item> {
        let is_chunk = |item: &&Item| matches!(item, Item::Chunk { .. });
        let chunks = asked.iter().filter(is_chunk).count();
        let mut items = Vec::new();
        // Manifests are small, and say how much there is to download.
        if asked.len() - chunks < MAX_MANIFESTS_ASKED {
            let packs = self.delivered.0..self.packs.len();
            items.extend(packs.map(Item::Manifest));
        }
        if chunks < MAX_CHUNKS_ASKED {
            items.extend(self.next_chunks());
        }
        items.retain(|&item| self.is_missing(item) && !lacks.contains(&item.pack()));
        let now = Instant::now();
        let is_free = |item: &&Item| !self.claims.contains_key(item);
        let is_slow = |item: &&Item| {
            let claim = &self.claims[item];
            !claim.workers.contains(&worker) && now.duration_since(claim.since) >= slow
        };
        let mut found = items.iter().find(is_free);
        if found.is_none() {
            found = items.iter().find(is_slow);
        }
        let item = *found?;
        let claim = self.claims.entry(item).or_insert(Claim {
            workers: Vec::new(),
            since: now,
        });
        claim.workers.push(worker);
        claim.since = now;
        Some(item)
    }

    /// The chunks that would be delivered next, of packs whose manifest is known.
    fn next_chunks(&self) -> impl Iterator<Item = Item> {
        let (first, delivered) = self.delivered;
        let packs = self.packs.iter().enumerate().skip(first);
        let chunks = packs.flat_map(move |(pack, state)| {
            let from = if pack == first { delivered } else { 0 };
            (from..state.chunks.len()).map(move |index| Item::Chunk { pack, index })
        });
        chunks.take(MAX_CHUNKS_AHEAD)
    }

    /// Lets others ask for what a worker's peer didn't send.
    fn release(&mut self, worker: usize, item: Item) {
        if let Some(claim) = self.claims.get_mut(&item) {
            claim.workers.retain(|&other| other != worker);
            if claim.workers.is_empty() {
                self.claims.remove(&item);
            }
        }
    }

    fn receive_manifest(&mut self, pack: usize, manifest: Manifest) {
        if self.is_missing(Item::Manifest(pack)) {
            self.claims.remove(&Item::Manifest(pack));
            self.packs[pack].chunks = vec![None; manifest.len()];
            self.packs[pack].manifest = Some(Arc::new(manifest));
            self.last_progress = Instant::now();
        }
    }

    fn receive_chunk(&mut self, worker: usize, pack: usize, index: usize, chunk: Vec<u8>) {
        let now = Instant::now();
        self.workers[worker].last_chunk = Some(now);
        let item = Item::Chunk { pack, index };
        // Someone else can have been faster.
        if self.is_missing(item) {
            self.claims.remove(&item);
            let share = &mut self.workers[worker].share;
            share.chunks += 1;
            share.bytes += chunk.len() as u64;
            self.packs[pack].chunks[index] = Some(chunk);
            self.last_progress = now;
        }
    }

    fn connected(&mut self, worker: usize) {
        self.workers[worker].is_connected = true;
        self.unreachable.clear();
    }

    fn disconnected(&mut self, worker: usize, asked: &VecDeque<Item>) {
        self.workers[worker].is_connected = false;
        self.workers[worker].last_chunk = None;
        for &item in asked {
            self.release(worker, item);
        }
        // Everyone gets another chance to replace it.
        self.unreachable.clear();
    }

    /// Takes the next piece out, if it has arrived.
    fn take(&mut self) -> Option<Piece> {
        let (pack, index) = self.delivered;
        let state = self.packs.get_mut(pack)?;
        state.manifest.as_ref()?;
        if index == state.chunks.len() {
            self.delivered = (pack + 1, 0);
            return Some(Piece::EndOfPack);
        }
        let chunk = state.chunks[index].take()?;
        self.delivered.1 += 1;
        Some(Piece::Chunk(chunk))
    }

    fn is_done(&self) -> bool {
        self.delivered.0 == self.packs.len()
    }

    fn progress(&self, slow: Duration) -> Progress {
        let shares = self.workers.iter().map(|worker| &worker.share);
        let is_sending = |worker: &&Worker| {
            let last = worker.last_chunk.filter(|_| worker.is_connected);
            last.is_some_and(|last| last.elapsed() < slow)
        };
        let is_known = self.packs.iter().all(|pack| pack.manifest.is_some());
        Progress {
            chunks: shares.clone().map(|share| share.chunks).sum(),
            bytes: shares.map(|share| share.bytes).sum(),
            total: is_known.then(|| self.packs.iter().map(|pack| pack.chunks.len()).sum()),
            peers: self.workers.iter().filter(is_sending).count(),
        }
    }

    fn summary(&self) -> Summary {
        let shares = self.workers.iter().map(|worker| worker.share.clone());
        let mut shares: Vec<_> = shares.filter(|share| share.chunks > 0).collect();
        shares.sort_by_key(|share| std::cmp::Reverse(share.bytes));
        Summary { shares }
    }
}

struct Download<'a, T> {
    transport: &'a T,
    waits: Waits,
    peers: Mutex<Peers>,
    /// Everyone gets told when it changes.
    board: watch::Sender<Board>,
}

impl<T: Transport> Download<'_, T> {
    /// Changes the board, and returns what `change` does.
    fn change<R>(&self, change: impl FnOnce(&mut Board) -> R) -> R {
        let mut result = None;
        self.board.send_modify(|board| result = Some(change(board)));
        result.expect("it was called")
    }

    /// Changes the board only if there is something to return.
    fn find<R>(&self, find: impl FnOnce(&mut Board) -> Option<R>) -> Option<R> {
        let mut found = None;
        self.board.send_if_modified(|board| {
            found = find(board);
            found.is_some()
        });
        found
    }

    /// Sends each piece on as soon as those before it were sent.
    async fn deliver(
        &self,
        pieces: &mpsc::Sender<Piece>,
        show: impl Fn(Progress) + Send + Sync,
    ) -> Result<Summary, String> {
        let mut changes = self.board.subscribe();
        let mut shown = Progress::default();
        loop {
            let progress = changes.borrow_and_update().progress(self.waits.slow);
            if progress != shown {
                show(progress.clone());
                shown = progress;
            }
            if let Some(piece) = self.find(Board::take) {
                let sent = pieces.send(piece).await;
                sent.map_err(|_| CANCELLED.to_owned())?;
                // Whoever gets the pieces may take a while, which isn't a peer's fault.
                self.change(|board| board.last_progress = Instant::now());
                continue;
            }
            let give_up = {
                let board = self.board.borrow();
                if board.is_done() {
                    return Ok(board.summary());
                }
                let is_hopeless = board.unreachable.len() >= board.working.len();
                let give_up = board.last_progress + self.waits.give_up;
                Some(give_up).filter(|&at| !is_hopeless && Instant::now() < at)
            };
            let Some(give_up) = give_up else {
                let mut peers = self.peers.lock().unwrap();
                return Err(peers.why_nobody_answered(self.transport));
            };
            tokio::select! {
                // This fails only if the board is gone.
                _ = changes.changed() => {}
                () = sleep_until(give_up) => {}
                () = pieces.closed() => return Err(CANCELLED.to_owned()),
            }
        }
    }

    /// Gets as much as possible from one peer, until it has nothing more to offer or gives
    /// a wrong answer.
    async fn work(&self, worker: usize) {
        let peer = self.board.borrow().workers[worker].share.peer;
        // The packs that it doesn't have.
        let mut lacks = HashSet::new();
        loop {
            let next = {
                let board = self.board.borrow();
                let pack = board.first_missing(&lacks);
                pack.map(|pack| (pack, board.packs[pack].id))
            };
            let Some((pack, id)) = next else { break };
            // This also shows that the peer has it, before others rely on that.
            match ask(self.transport, peer, self.waits, &WantedManifest(id)).await {
                Some(Ok((stream, manifest))) => {
                    self.change(|board| {
                        board.connected(worker);
                        board.receive_manifest(pack, manifest);
                    });
                    let before = self.board.borrow().workers[worker].share.chunks;
                    let mut asked = VecDeque::new();
                    let result = self.talk(worker, stream, &mut asked, &mut lacks).await;
                    self.change(|board| board.disconnected(worker, &asked));
                    match result {
                        Ok(()) => break,
                        Err(Error::Connection(_)) => {
                            // Others can go on with what it didn't send.
                            if self.board.borrow().workers[worker].share.chunks == before {
                                sleep(self.waits.pause).await;
                            }
                        }
                        Err(error) => {
                            self.blame(peer, &error);
                            break;
                        }
                    }
                }
                Some(Err(error)) => {
                    self.blame(peer, &error);
                    if !matches!(error, Error::UnknownPack) {
                        break;
                    }
                    lacks.insert(pack);
                }
                None => {
                    self.change(|board| board.unreachable.insert(worker));
                    sleep(self.waits.pause).await;
                }
            }
        }
        self.change(|board| {
            board.working.remove(&worker);
            board.unreachable.remove(&worker);
        });
    }

    fn blame(&self, peer: OnionAddress, error: &Error) {
        let mut peers = self.peers.lock().unwrap();
        peers.blame(self.transport, peer, error);
    }

    /// Asks for one thing after another over a connection, until the peer has nothing more
    /// to offer. When this fails, `asked` is what didn't arrive.
    async fn talk(
        &self,
        worker: usize,
        mut stream: T::Stream,
        asked: &mut VecDeque<Item>,
        lacks: &mut HashSet<usize>,
    ) -> Result<(), Error> {
        let slow = self.waits.slow;
        let mut changes = self.board.subscribe();
        loop {
            // What changes from here on isn't missed.
            changes.borrow_and_update();
            while let Some(item) = self.find(|board| board.claim(worker, asked, lacks, slow)) {
                asked.push_back(item);
                let id = self.board.borrow().packs[item.pack()].id;
                let asking = async {
                    match item {
                        Item::Manifest(_) => protocol::ask_for_manifest(&mut stream, id).await,
                        Item::Chunk { index, .. } => {
                            protocol::ask_for_chunk(&mut stream, id, index).await
                        }
                    }
                };
                in_time(self.waits, asking).await?;
            }
            let Some(&item) = asked.front() else {
                if self.board.borrow().first_missing(lacks).is_none() {
                    return Ok(());
                }
                tokio::select! {
                    _ = changes.changed() => {}
                    // Then others may have become slow.
                    () = sleep(slow / 4) => {}
                }
                continue;
            };
            match self.receive(worker, &mut stream, item).await {
                Ok(()) => {}
                // It may have the others.
                Err(error @ Error::UnknownPack) => {
                    lacks.insert(item.pack());
                    self.change(|board| board.release(worker, item));
                    let peer = self.board.borrow().workers[worker].share.peer;
                    self.blame(peer, &error);
                }
                Err(error) => return Err(error),
            }
            asked.pop_front();
        }
    }

    /// Waits for something that was asked, and puts it on the board.
    async fn receive(
        &self,
        worker: usize,
        stream: &mut T::Stream,
        item: Item,
    ) -> Result<(), Error> {
        let (id, manifest) = {
            let pack = &self.board.borrow().packs[item.pack()];
            (pack.id, pack.manifest.clone())
        };
        match (item, manifest) {
            (Item::Chunk { pack, index }, Some(manifest)) => {
                let chunk = protocol::receive_chunk(stream, &manifest, index);
                let chunk = in_time(self.waits, chunk).await?;
                self.change(|board| board.receive_chunk(worker, pack, index, chunk));
            }
            (item, _) => {
                let manifest = protocol::receive_manifest(stream, id);
                let manifest = in_time(self.waits, manifest).await?;
                self.change(|board| board.receive_manifest(item.pack(), manifest));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use gittorrent_core::chunks::CHUNK_SIZE;

    use super::*;

    const SLOW: Duration = Duration::from_secs(20);

    /// A board for packs with this many chunks, and two peers.
    fn board(sizes: &[u8]) -> (Board, Vec<Manifest>) {
        let pack = |(number, &size): (usize, &u8)| {
            let content = vec![number as u8; usize::from(size) * CHUNK_SIZE];
            Manifest::of(&content[..]).unwrap()
        };
        let manifests: Vec<_> = sizes.iter().enumerate().map(pack).collect();
        let ids: Vec<_> = manifests.iter().map(Manifest::id).collect();
        let peers = [1, 2].map(|key| OnionAddress::from_public_key([key; 32]));
        (Board::new(&ids, &peers), manifests)
    }

    /// Like `board`, but the manifests have arrived.
    fn started(sizes: &[u8]) -> Board {
        let (mut board, manifests) = board(sizes);
        for (pack, manifest) in manifests.into_iter().enumerate() {
            board.receive_manifest(pack, manifest);
        }
        board
    }

    fn chunk(pack: usize, index: usize) -> Item {
        Item::Chunk { pack, index }
    }

    /// Claims as much as a worker can ask its peer for at once.
    fn claim_all(board: &mut Board, worker: usize, lacks: &[usize]) -> VecDeque<Item> {
        let lacks = lacks.iter().copied().collect();
        let mut asked = VecDeque::new();
        while let Some(item) = board.claim(worker, &asked, &lacks, SLOW) {
            asked.push_back(item);
        }
        asked
    }

    #[tokio::test]
    async fn every_peer_is_asked_for_something_else() {
        let (mut board, manifests) = board(&[6, 6]);
        assert_eq!(claim_all(&mut board, 0, &[]), [0, 1].map(Item::Manifest));
        assert_eq!(claim_all(&mut board, 1, &[]), []);
        for (pack, manifest) in manifests.into_iter().enumerate() {
            board.receive_manifest(pack, manifest);
        }
        let first = [0, 1, 2, 3].map(|index| chunk(0, index));
        assert_eq!(claim_all(&mut board, 0, &[]), first);
        let second = [chunk(0, 4), chunk(0, 5), chunk(1, 0), chunk(1, 1)];
        assert_eq!(claim_all(&mut board, 1, &[]), second);
    }

    #[tokio::test]
    async fn peers_arent_asked_for_packs_that_they_lack() {
        let mut board = started(&[2, 1]);
        assert_eq!(board.first_missing(&HashSet::from([0])), Some(1));
        assert_eq!(claim_all(&mut board, 0, &[0]), [chunk(1, 0)]);
        assert_eq!(board.first_missing(&HashSet::from([0, 1])), None);
    }

    #[tokio::test]
    async fn what_a_lost_connection_didnt_bring_is_free_again() {
        let mut board = started(&[4]);
        let mut asked = claim_all(&mut board, 0, &[]);
        assert_eq!(claim_all(&mut board, 1, &[]), []);
        asked.pop_front();
        board.receive_chunk(0, 0, 0, vec![1]);
        board.disconnected(0, &asked);
        assert_eq!(claim_all(&mut board, 1, &[]), asked);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_chunks_are_asked_of_one_more_peer_at_a_time() {
        let mut board = started(&[2]);
        let asked = claim_all(&mut board, 0, &[]);
        tokio::time::advance(SLOW - Duration::from_secs(1)).await;
        assert_eq!(claim_all(&mut board, 1, &[]), []);
        tokio::time::advance(Duration::from_secs(1)).await;
        // The first peer was asked already.
        assert_eq!(claim_all(&mut board, 0, &[]), []);
        assert_eq!(claim_all(&mut board, 1, &[]), asked);

        // Only the first answer counts, and it isn't delivered again.
        board.receive_chunk(1, 0, 0, vec![1]);
        assert_eq!(board.take(), Some(Piece::Chunk(vec![1])));
        board.receive_chunk(0, 0, 0, vec![1]);
        assert_eq!(board.take(), None);
        let shares = board.summary().shares;
        assert_eq!(shares.len(), 1);
        assert_eq!((shares[0].chunks, shares[0].bytes), (1, 1));
        // The other peer is still being asked for the second one.
        board.release(1, chunk(0, 1));
        assert_eq!(claim_all(&mut board, 1, &[]), []);
    }

    #[tokio::test]
    async fn only_so_much_is_kept_ahead_of_a_missing_chunk() {
        let mut board = started(&[MAX_CHUNKS_AHEAD as u8 + 2]);
        assert_eq!(claim_all(&mut board, 0, &[]).len(), MAX_CHUNKS_ASKED);
        for index in MAX_CHUNKS_ASKED..MAX_CHUNKS_AHEAD {
            let item = board.claim(1, &VecDeque::new(), &HashSet::new(), SLOW);
            assert_eq!(item, Some(chunk(0, index)));
            board.receive_chunk(1, 0, index, vec![1]);
        }
        assert_eq!(claim_all(&mut board, 1, &[]), []);
        board.receive_chunk(0, 0, 0, vec![1]);
        assert!(board.take().is_some());
        let next = chunk(0, MAX_CHUNKS_AHEAD);
        assert_eq!(claim_all(&mut board, 1, &[]), [next]);
    }

    #[tokio::test]
    async fn pieces_are_delivered_in_order() {
        let (mut board, manifests) = board(&[2, 0]);
        assert_eq!(board.take(), None);
        for (pack, manifest) in manifests.into_iter().enumerate() {
            board.receive_manifest(pack, manifest);
        }
        board.receive_chunk(0, 0, 1, vec![2]);
        assert_eq!(board.take(), None);
        board.receive_chunk(1, 0, 0, vec![1]);
        let pieces: Vec<_> = std::iter::from_fn(|| board.take()).collect();
        let [first, second] = [1, 2].map(|byte| Piece::Chunk(vec![byte]));
        assert_eq!(pieces, [first, second, Piece::EndOfPack, Piece::EndOfPack]);
        assert!(board.is_done());
    }

    #[tokio::test(start_paused = true)]
    async fn progress_counts_the_peers_that_are_sending_now() {
        let (mut board, manifests) = board(&[3]);
        board.connected(0);
        board.connected(1);
        assert_eq!(board.progress(SLOW), Progress::default());
        board.receive_manifest(0, manifests[0].clone());
        board.receive_chunk(0, 0, 0, vec![1]);
        board.receive_chunk(1, 0, 1, vec![1, 2]);
        let progress = Progress {
            chunks: 2,
            bytes: 3,
            total: Some(3),
            peers: 2,
        };
        assert_eq!(board.progress(SLOW), progress);
        board.disconnected(0, &VecDeque::new());
        assert_eq!(board.progress(SLOW).peers, 1);
        tokio::time::advance(SLOW).await;
        assert_eq!(board.progress(SLOW).peers, 0);
    }
}
