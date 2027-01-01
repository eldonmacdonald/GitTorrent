//! TEST ONLY: a peer that shows everything it receives, and misbehaves on
//! request. `scripts/dev-net.sh testpeer` runs it.

pub mod ask;
pub mod compare;
pub mod misbehaviour;
mod observe;
mod oversized;
mod patch;
mod readable;
mod take;

use std::collections::HashSet;
use std::convert::Infallible;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use gittorrent::local;
use gittorrent_core::chunks::{CHUNK_SIZE, Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{PatchId, Records};
use gittorrent_core::url::RepoUrl;
use gittorrent_net::protocol::{self, Source};
use gittorrent_net::swarm::{self, Piece, Waits};
use gittorrent_net::transport::{Host, Transport};
use tokio::sync::mpsc;

use misbehaviour::{Change, Misbehaviour, Part};
use observe::{Log, Observed};
use oversized::Oversized;
use take::Takes;

pub struct Options {
    pub url: RepoUrl,
    pub misbehaviour: Option<Misbehaviour>,
    /// The data folder of each node that it may contact.
    pub nodes: Vec<PathBuf>,
    /// Each run saves what it receives in a new folder in this one.
    pub messages: PathBuf,
}

/// Downloads the repo at the URL, then serves it until something stops the
/// program. What it receives and does is written to `output`.
pub async fn run(
    transport: impl Transport,
    waits: Waits,
    options: Options,
    output: impl Write + Send + 'static,
) -> Result<Infallible, String> {
    let url = options.url;
    let known = known_addresses(&options.nodes, &url)?;

    let log = Log::new(&options.messages, output)
        .map_err(|e| format!("can't write to {}: {e}", options.messages.display()))?;
    let log = Arc::new(log);
    log.say(&format!(
        "Saving everything that it receives in {}",
        log.dir().display()
    ));
    log.say("Joining the repo through Tor. This can take a minute...");
    let observed = Observed::new(Arc::new(transport), known, log.clone());
    let mut repo = download(&observed, &url, waits).await?;
    let change = match options.misbehaviour {
        Some(misbehaviour) => Some(misbehaviour.apply(&mut repo)?),
        None => None,
    };

    let host = observed.host(url.repo).map_err(|e| e.to_string())?;
    let Host {
        address,
        reachable,
        mut connections,
    } = host;
    let shared = Arc::new(Shared {
        repo: Mutex::new(repo),
        change,
        log: log.clone(),
    });
    let takes = match options.misbehaviour {
        None => Some(Takes::PassesOn),
        Some(Misbehaviour::KeptOffers) => Some(Takes::Keeps),
        // It only ever serves what it downloaded at the start.
        Some(_) => None,
    };
    tokio::spawn(async move {
        while let Some(mut stream) = connections.next().await {
            let shared = shared.clone();
            tokio::spawn(async move {
                // If this fails, it is up to the other node to try again.
                match protocol::serve(&mut stream, url.repo, &*shared).await {
                    Ok(Some(offered)) => {
                        // If this fails, the other node can offer it again.
                        let _ = shared.take(stream, url.repo, offered, takes, waits).await;
                    }
                    Err(error) => {
                        if let Some(oversized) = Oversized::from_error(&error) {
                            // Honest nodes close a connection by themselves after `stall`.
                            let wait = waits.stall / 2;
                            oversized.offer(&mut stream, wait, &shared.log).await;
                        }
                    }
                    Ok(None) => {}
                }
            });
        }
    });
    log.say("Joined it. Waiting until others can reach this peer. This can take a minute...");
    swarm::wait_until_reachable(observed.transport(), address, reachable, waits)
        .await
        .map_err(|error| format!("nobody can reach this peer yet: {error}. Try again later"))?;
    log.say(match options.misbehaviour {
        None => "Ready, and behaving like any other peer.",
        Some(_) => "Ready, and misbehaving as requested.",
    });
    let url = RepoUrl {
        repo: url.repo,
        peers: vec![address],
    };
    log.say(&format!("URL: {url}"));
    log.say(&format!("To clone from it, run: git clone '{url}' copy"));
    std::future::pending().await
}

/// Where the nodes that are running share the repo. Fails if the URL has any other
/// address.
fn known_addresses(nodes: &[PathBuf], url: &RepoUrl) -> Result<HashSet<OnionAddress>, String> {
    let known: HashSet<_> = nodes
        .iter()
        .filter_map(|node| local::host_if_running(node, url.repo).ok())
        .collect();
    if let Some(stranger) = url.peers.iter().find(|&peer| !known.contains(peer)) {
        return Err(format!(
            "refusing to contact {stranger}, because no node that scripts/dev-net.sh is running shares this repo there"
        ));
    }
    Ok(known)
}

/// What it got, and gives to others.
struct Repo {
    records: Records,
    packs: Vec<Pack>,
    /// Whom it names to those who ask for other peers. A genuine peer would name those
    /// that it got the repo from. This one doesn't, so that a node that clones from it
    /// can't get around it.
    peers: Vec<String>,
    /// The signed records of the patch that it made itself, if it made one, and of those that
    /// others gave it.
    patches: Vec<(PatchId, Vec<u8>)>,
}

struct Pack {
    id: PackId,
    manifest: Manifest,
    content: Vec<u8>,
}

/// Gets a whole repo and checks it, like any other peer.
async fn download(transport: &impl Transport, url: &RepoUrl, waits: Waits) -> Result<Repo, String> {
    let fetched = swarm::fetch_records(transport, url, waits).await?;
    let (records, state) = (fetched.records, fetched.state);
    let (sender, pieces) = mpsc::channel(1);
    let download = async {
        let packs = &state.packs;
        let result = swarm::download(transport, url, packs, waits, &sender, |_| {}).await;
        drop(sender);
        result
    };
    let (result, packs) = tokio::join!(download, collect(pieces));
    result?;
    let packs = packs.map_err(|e| e.to_string())?;
    Ok(Repo {
        records,
        packs,
        peers: Vec::new(),
        patches: Vec::new(),
    })
}

/// Puts packs together from their chunks.
async fn collect(mut pieces: mpsc::Receiver<Piece>) -> io::Result<Vec<Pack>> {
    let mut packs = Vec::new();
    let mut content = Vec::new();
    while let Some(piece) = pieces.recv().await {
        match piece {
            Piece::Chunk(chunk) => content.extend(chunk),
            Piece::EndOfPack => {
                let content = std::mem::take(&mut content);
                let manifest = Manifest::of(&content[..])?;
                packs.push(Pack {
                    id: manifest.id(),
                    manifest,
                    content,
                });
            }
        }
    }
    Ok(packs)
}

/// What it serves.
struct Shared {
    repo: Mutex<Repo>,
    /// How this differs from the genuine repo.
    change: Option<Change>,
    log: Arc<Log>,
}

impl Shared {
    /// Reads something of the pack with this ID.
    fn with_pack<T>(&self, id: PackId, read: impl FnOnce(&Pack) -> T) -> Option<T> {
        let repo = self.repo.lock().unwrap();
        repo.packs.iter().find(|pack| pack.id == id).map(read)
    }

    /// Lets the tester know when another node is about to get what was changed. Fails if
    /// that is oversized, so that `Oversized::offer` can take over.
    fn announce(&self, part: Part) -> io::Result<()> {
        if let Some(change) = &self.change
            && change.affects(&part)
        {
            self.log.say(&format!("Sending {}", change.description));
            if let Some(length) = change.offers {
                return Err(io::Error::other(Oversized(length)));
            }
        }
        Ok(())
    }
}

impl Source for Shared {
    fn records(&self) -> io::Result<Records> {
        self.announce(Part::Records)?;
        Ok(self.repo.lock().unwrap().records.clone())
    }

    fn manifest(&self, id: PackId) -> io::Result<Option<Manifest>> {
        self.announce(Part::Manifest(id))?;
        Ok(self.with_pack(id, |pack| pack.manifest.clone()))
    }

    fn chunk(&self, id: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        self.announce(Part::Chunk(id, index))?;
        let chunk = self.with_pack(id, |pack| {
            let chunk = pack.content.chunks(CHUNK_SIZE).nth(index);
            chunk.map(<[u8]>::to_owned)
        });
        Ok(chunk.flatten())
    }

    fn patches(&self) -> io::Result<Vec<PatchId>> {
        let repo = self.repo.lock().unwrap();
        Ok(repo.patches.iter().map(|(id, _)| *id).collect())
    }

    fn patch(&self, id: PatchId) -> io::Result<Option<Vec<u8>>> {
        self.announce(Part::Patch(id))?;
        let repo = self.repo.lock().unwrap();
        let patch = repo.patches.iter().find(|(own, _)| *own == id);
        Ok(patch.map(|(_, signed)| signed.clone()))
    }

    fn peers(&self) -> Vec<String> {
        // A list of peers is never oversized.
        let _ = self.announce(Part::Peers);
        self.repo.lock().unwrap().peers.clone()
    }
}
