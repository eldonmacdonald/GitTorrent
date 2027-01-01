//! Regularly gets the newest official state of each repo that this node got from
//! others, so that it doesn't pass on an old one. It only changes what the node
//! stores, never the user's git repos.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::future::join_all;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{PatchId, Records, RepoId, State};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::monitor::{Monitor, Monitored, Purpose};
use gittorrent_net::pex::Contacts;
use gittorrent_net::protocol::{self, Error, Source};
use gittorrent_net::swarm::{self, Piece, Waits};
use gittorrent_net::transport::Transport;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use crate::daemon::without_self;
use crate::fetch;
use crate::seed::Copies;
use crate::sending::Sending;
use crate::unlocked::now;

/// How often to check whether a wait is over. Timers stop while the computer
/// sleeps.
pub(crate) const CHECK: Duration = Duration::from_secs(60);

/// How many known peers to ask at once, in addition to those that the user named.
pub(crate) const MAX_ASKED: usize = 8;

/// How many announced addresses this node tries at once, and how many offers it accepts
/// at once. Others can wait for the next time.
pub(crate) const MAX_CHECKS: usize = 16;
pub(crate) const MAX_TAKEN: usize = 8;

/// How long to wait before each sync. The time is random and differs for each repo,
/// so that nobody can tell from it which ones are on the same node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    /// The longest wait after the daemon started.
    pub first: Duration,
    /// The shortest and longest ones after a sync.
    pub min: Duration,
    pub max: Duration,
    /// The shortest and longest time between submitting a patch and sending it, so that nobody
    /// can match it to when its author is online.
    pub patch_min: Duration,
    pub patch_max: Duration,
    /// The longest wait before this node sends what it couldn't send in time. The shortest one
    /// is `patch_min` too.
    pub late_max: Duration,
    /// Whether a node tells others at once that it has a new repo, instead of only when
    /// it syncs. Only tests turn this off.
    pub announces_new: bool,
}

impl Times {
    pub const NORMAL: Self = Self {
        first: Duration::from_secs(20 * 60),
        min: Duration::from_secs(20 * 60),
        max: Duration::from_secs(40 * 60),
        patch_min: Duration::from_secs(5 * 60),
        patch_max: Duration::from_secs(60 * 60),
        late_max: Duration::from_secs(20 * 60),
        announces_new: true,
    };

    /// Those that this program uses.
    pub fn current() -> Self {
        #[cfg(feature = "test-transport")]
        if crate::test_network::is_used() {
            return crate::test_network::times();
        }
        #[cfg(feature = "test-fast")]
        return crate::fast::TIMES;
        #[cfg(not(feature = "test-fast"))]
        Self::NORMAL
    }

    pub(crate) fn after_start(&self) -> Duration {
        random(Duration::ZERO, self.first)
    }

    pub(crate) fn after_sync(&self) -> Duration {
        random(self.min, self.max)
    }

    pub(crate) fn after_submission(&self) -> Duration {
        random(self.patch_min, self.patch_max)
    }

    pub(crate) fn late(&self) -> Duration {
        random(self.patch_min, self.late_max)
    }
}

impl fmt::Display for Times {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Each repo syncs up to {} after the daemon starts, then {} to {} after each sync.\nA patch is sent {} to {} after it is submitted.",
            humantime::format_duration(self.first),
            humantime::format_duration(self.min),
            humantime::format_duration(self.max),
            humantime::format_duration(self.patch_min),
            humantime::format_duration(self.patch_max),
        )
    }
}

fn random(min: Duration, max: Duration) -> Duration {
    let random = getrandom::u32().expect("the system has random numbers");
    min + (max - min).mul_f64(f64::from(random) / f64::from(u32::MAX))
}

/// The syncs of one repo since the daemon started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Syncs {
    pub last: Option<Sync>,
    /// When the next one starts, or `None` during a sync.
    pub next: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync {
    pub ended: SystemTime,
    /// Why it failed, if it did.
    pub result: Result<(), String>,
}

/// Why peers can't tell what the newest state of a repo is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Doubt {
    /// Nobody gave a genuine state, or this node saw a newer one that it doesn't have.
    Unknown(String),
    /// Everyone who answered has an older state than this node. That is normal until they
    /// sync, but they could also be hiding something newer.
    PeersBehind(String),
}

impl Doubt {
    pub fn reason(self) -> String {
        match self {
            Self::Unknown(reason) | Self::PeersBehind(reason) => reason,
        }
    }
}

impl From<String> for Doubt {
    fn from(reason: String) -> Self {
        Self::Unknown(reason)
    }
}

pub(crate) struct Syncer<T> {
    pub store: Arc<Store>,
    pub data_dir: PathBuf,
    pub transport: Arc<T>,
    pub monitor: Arc<Monitor>,
    pub waits: Waits,
    pub times: Times,
    pub syncs: Mutex<HashMap<RepoId, Syncs>>,
    /// Who else shares each repo.
    pub contacts: Arc<Contacts>,
    /// These limit what others can make this node do at the same time.
    pub checks: Semaphore,
    pub taking: Semaphore,
    /// What this node's user publishes.
    pub sending: Mutex<HashMap<RepoId, Arc<Sending>>>,
}

/// Where the packs of a new state come from.
pub(crate) trait Packs {
    fn send(
        &mut self,
        packs: &[PackId],
        pieces: &mpsc::Sender<Piece>,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

/// Peers that this node asks for them.
struct FromPeers<'a, T> {
    transport: Monitored<T>,
    url: &'a RepoUrl,
    waits: Waits,
}

impl<T: Transport> Packs for FromPeers<'_, T> {
    async fn send(&mut self, packs: &[PackId], to: &mpsc::Sender<Piece>) -> Result<(), String> {
        let (transport, url) = (&self.transport, self.url);
        let downloaded = swarm::download(transport, url, packs, self.waits, to, |_| {}).await;
        downloaded.map(|_| ())
    }
}

/// The connection of a peer that offered them.
pub(crate) struct FromOffer<'a, S> {
    pub stream: &'a mut S,
    pub waits: Waits,
    /// What went wrong, if something did.
    pub error: Option<Error>,
}

impl<S> Packs for FromOffer<'_, S>
where
    S: AsyncRead + AsyncWrite + Send + Unpin,
{
    async fn send(&mut self, packs: &[PackId], to: &mpsc::Sender<Piece>) -> Result<(), String> {
        let received = swarm::receive_packs(self.stream, packs, self.waits, to).await;
        received.map_err(|error| {
            let reason = error.to_string();
            self.error = Some(error);
            reason
        })
    }
}

impl<T: Transport> Syncer<T> {
    /// Syncs a repo again and again, for the first time after `wait`. After each sync,
    /// it also looks for more peers and patches, even for a repo that is published here.
    pub async fn run(&self, repo: RepoId, wait: Duration) {
        self.wait(repo, wait).await;
        loop {
            if let Some(result) = self.sync(repo).await {
                let ended = SystemTime::now();
                self.change(repo, |syncs| syncs.last = Some(Sync { ended, result }));
            }
            // A peer that is slow must not delay the next sync. Nor must one that is offline
            // delay the patches that others have.
            let meet = async {
                let (peers, answered) = (Vec::new(), Notify::new());
                let url = RepoUrl { repo, peers };
                tokio::join!(self.meet_peers(repo), self.get_patches(&url, &answered));
                std::future::pending().await
            };
            tokio::select! {
                () = self.wait(repo, self.times.after_sync()) => {}
                () = meet => {}
            }
        }
    }

    async fn wait(&self, repo: RepoId, mut wait: Duration) {
        loop {
            let next = SystemTime::now() + wait;
            self.change(repo, |syncs| syncs.next = Some(next));
            let end = now() + wait;
            while now() < end {
                sleep(end.saturating_sub(now()).min(CHECK)).await;
            }
            if now() - end < CHECK {
                break;
            }
            // The computer slept meanwhile. Other repos can be late too, and syncing
            // them all at once would show that they are on the same node.
            wait = self.times.after_start();
        }
        self.change(repo, |syncs| syncs.next = None);
    }

    fn change(&self, repo: RepoId, change: impl FnOnce(&mut Syncs)) {
        change(self.syncs.lock().unwrap().entry(repo).or_default());
    }

    /// Gets the newest state that peers have, along with its packs. Returns `None`
    /// if this node publishes the repo, so that nobody has a newer one.
    pub async fn sync(&self, repo: RepoId) -> Option<Result<(), String>> {
        match self.store.peers(repo) {
            Ok(peers) if peers.is_empty() => None,
            Ok(peers) => Some(self.sync_from(repo, peers).await),
            Err(error) => Some(Err(error.to_string())),
        }
    }

    async fn sync_from(&self, repo: RepoId, peers: Vec<OnionAddress>) -> Result<(), String> {
        let url = without_self(&self.store, &RepoUrl { repo, peers });
        let (new, state) = match self.fetch_records(&url).await {
            Ok(newest) => newest,
            Err(Doubt::PeersBehind(_)) => return Ok(()),
            Err(Doubt::Unknown(reason)) => return Err(reason),
        };
        let mut packs = FromPeers {
            transport: self.transport(repo, Purpose::Download),
            url: &self.with_contacts(&url),
            waits: self.waits,
        };
        self.store_newer(&new, &state, &mut packs).await
    }

    /// Adds others who may share the repo to those in the URL.
    pub fn with_contacts(&self, url: &RepoUrl) -> RepoUrl {
        let mut others = self.contacts.all(url.repo);
        others.retain(|peer| !url.peers.contains(peer));
        others.truncate(MAX_ASKED);
        let peers = [&url.peers[..], &others].concat();
        RepoUrl { peers, ..*url }
    }

    /// Gets the newest records that the peers in the URL have. If the repo is stored here,
    /// this asks other known peers too, and refuses a state that is older than one that
    /// it saw before. Otherwise, only the URL says where it should be.
    pub async fn fetch_records(&self, url: &RepoUrl) -> Result<(Records, State), Doubt> {
        let transport = self.transport(url.repo, Purpose::GetState);
        let stored = self.store.records(url.repo);
        let asked = match stored {
            Ok(None) => url.clone(),
            _ => self.with_contacts(url),
        };
        let fetched = swarm::fetch_records(&transport, &asked, self.waits).await?;
        for &peer in &fetched.answered {
            self.contacts.answered(url.repo, peer);
        }
        self.contacts.learn(url.repo, &fetched.others);
        // Others can make up for a damaged repo.
        if stored.is_ok() {
            self.refuse_older(&fetched.records, &fetched.state)?;
        }
        Ok((fetched.records, fetched.state))
    }

    /// Asks the known peers who has the newest state of a stored repo, so that this node
    /// isn't needed for it. If nobody is known to have it, this fails with the reason.
    pub async fn find_copies(&self, repo: RepoId) -> Result<Vec<OnionAddress>, String> {
        let stored = self.store.records(repo).map_err(|e| e.to_string())?;
        let stored = stored.ok_or("this node doesn't have that repo")?;
        let number = stored.verify(repo).map_err(|e| e.to_string())?.number;
        let peers = Vec::new();
        let url = self.with_contacts(&RepoUrl { repo, peers });
        if url.peers.is_empty() {
            return Err("this node doesn't know anyone else who shares it".to_owned());
        }
        let transport = self.transport(repo, Purpose::GetState);
        let fetched = swarm::fetch_records(&transport, &url, self.waits).await?;
        let theirs = fetched.state.number;
        if theirs > number || fetched.records.state == stored.state {
            return Ok(fetched.newest);
        }
        Err(if theirs < number {
            format!(
                "everyone who answered has only the older official state number {theirs}, but this node has number {number}"
            )
        } else {
            format!("everyone who answered has a different official state number {number}")
        })
    }

    /// Fails if this node ever saw a newer state than this one, which peers have. If not,
    /// it is remembered, even if its packs can't be downloaded.
    fn refuse_older(&self, records: &Records, state: &State) -> Result<(), Doubt> {
        let error = |e: io::Error| Doubt::Unknown(e.to_string());
        let newest = self.store.see(state.repo, records).map_err(error)?;
        let Some(newest) = newest.filter(|newest| newest.number > state.number) else {
            return Ok(());
        };
        let (old, new) = (state.number, newest.number);
        let stored = self.store.state(state.repo).map_err(error)?;
        Err(if stored.is_some_and(|stored| stored.number >= new) {
            Doubt::PeersBehind(format!(
                "everyone who answered has only the older official state number {old}, so this computer keeps number {new}. If there is a newer one, they don't have it yet or are hiding it"
            ))
        } else {
            Doubt::Unknown(format!(
                "everyone who answered has only the older official state number {old}, but this computer has already seen number {new}. Try again later, when others are online"
            ))
        })
    }

    /// Stores a state with everything in it, unless this node has a newer one.
    async fn store_newer(
        &self,
        new: &Records,
        state: &State,
        from: &mut (impl Packs + Send),
    ) -> Result<(), String> {
        let repo = state.repo;
        loop {
            let old = self.store.records(repo).map_err(|e| e.to_string())?;
            let old = old.ok_or("this node doesn't have the repo any more")?;
            // Peers can be behind this node.
            if old.verify(repo).map_err(|e| e.to_string())?.number >= state.number {
                return Ok(());
            }
            // A damaged one can be replaced.
            let is_missing =
                |pack: &PackId| !matches!(self.store.manifest(repo, *pack), Ok(Some(_)));
            let mut packs = fetch::new_packs(state, None);
            packs.retain(is_missing);
            let mut copies = self.collect(&packs, from).await?;

            let (store, signed) = (self.store.clone(), new.state.clone());
            let update = move || store.update_before_git(repo, &old, signed, &mut copies.packs);
            let updated = spawn_blocking(update).await.map_err(|e| e.to_string())?;
            if updated.map_err(|e| e.to_string())? {
                return Ok(());
            }
            // The user fetched or pushed at the same time, so look again.
        }
    }

    pub(crate) async fn collect(
        &self,
        packs: &[PackId],
        from: &mut (impl Packs + Send),
    ) -> Result<Copies, String> {
        let mut copies = Copies::new(&self.data_dir);
        if packs.is_empty() {
            return Ok(copies);
        }
        let (sender, mut pieces) = mpsc::channel(1);
        // Writing to the disk shouldn't keep other nodes waiting.
        let collect = spawn_blocking(move || {
            while let Some(piece) = pieces.blocking_recv() {
                copies.add(&piece)?;
            }
            io::Result::Ok(copies)
        });
        let downloaded = from.send(packs, &sender).await;
        drop(sender);
        let copies = collect.await.map_err(|e| e.to_string())?;
        // If this failed, it is also why the download did.
        let copies = copies.map_err(|e| e.to_string())?;
        downloaded?;
        Ok(copies)
    }

    /// Tells others at once where this node shares a repo that it just got. Before that,
    /// it waits until they can reach that address.
    pub async fn introduce(&self, repo: RepoId, address: OnionAddress, reachable: Reachable) {
        if self.contacts.all(repo).is_empty() {
            return;
        }
        let transport = self.transport(repo, Purpose::CheckAddress);
        // If this fails, others may still be able to, and finding more peers helps anyway.
        let _ = swarm::wait_until_reachable(&transport, address, reachable, self.waits).await;
        self.meet_peers(repo).await;
    }

    /// Tells some of the known peers where this node shares the repo, and asks them who
    /// else does.
    pub async fn meet_peers(&self, repo: RepoId) {
        let own = self.store.address(repo).ok().flatten();
        let peers = self.contacts.next(repo, MAX_ASKED);
        let meet = |peer| async move { (peer, self.meet(repo, peer, own).await) };
        let met = join_all(peers.into_iter().map(meet)).await;
        // Otherwise, this node may have lost its own connection.
        if met.iter().any(|(_, has_answered)| *has_answered) {
            for (peer, _) in met.iter().filter(|(_, has_answered)| !has_answered) {
                self.contacts.missed(repo, *peer);
            }
        }
    }

    /// Returns whether this peer shares the repo. If so, it is remembered.
    async fn meet(&self, repo: RepoId, peer: OnionAddress, own: Option<OnionAddress>) -> bool {
        let transport = self.transport(repo, Purpose::FindPeers);
        match swarm::find_peers(&transport, peer, repo, own, self.waits).await {
            Some(Ok(others)) => {
                self.contacts.answered(repo, peer);
                self.contacts.learn(repo, &others);
                true
            }
            Some(Err(error)) => {
                // Someone can stop sharing a repo at any time.
                if !matches!(error, Error::UnknownRepo) {
                    transport.report(Some(peer), &error.to_string());
                }
                self.contacts.remove(repo, peer);
                false
            }
            None => false,
        }
    }

    /// Finds out whether the repo is really at an address that someone announced.
    pub async fn check(&self, repo: RepoId, peer: OnionAddress) {
        // Whoever was left out announces themselves again.
        if let Ok(_permit) = self.checks.try_acquire()
            && self.contacts.is_unsure(repo, peer)
        {
            self.meet(repo, peer, None).await;
        }
    }

    /// Takes the state with this number from a peer that offered it over this connection,
    /// unless this node has it already. Nobody learns who the peer is. What this node holds
    /// back is taken like by any other node, or an offer would show that it is here.
    pub async fn take<S>(&self, stream: &mut S, repo: RepoId, number: u64)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let permit = self.taking.try_acquire();
        let held_back = self.store.held_back(repo).ok().flatten();
        let stored = match &held_back {
            Some((_, offered)) => Ok(Some(offered.clone())),
            None => self.store.state(repo),
        };
        let seen = self.store.newest_seen(repo);
        let is_newer = matches!(stored, Ok(Some(stored)) if stored.number < number);
        let is_older = !matches!(seen, Ok(Some(seen)) if seen.number <= number);
        let accept = is_newer && !is_older && permit.is_ok();
        if protocol::answer_offer(stream, accept).await.is_err() || !accept {
            return;
        }
        let records = protocol::request_records(stream, repo);
        let (result, is_lost) = match swarm::in_time(self.waits, records).await {
            // It can have another state than the one that it offered.
            Ok((records, state)) => match self.refuse_older(&records, &state) {
                Ok(()) => {
                    let mut packs = FromOffer {
                        stream,
                        waits: self.waits,
                        error: None,
                    };
                    let result = match held_back {
                        Some((_, offered)) if self.has_all(&state) => {
                            self.take_own(&records, &state, &offered, &mut packs).await
                        }
                        _ => self.store_newer(&records, &state, &mut packs).await,
                    };
                    (result, matches!(packs.error, Some(Error::Connection(_))))
                }
                Err(doubt) => (Err(doubt.reason()), false),
            },
            Err(error) => {
                let is_lost = matches!(error, Error::Connection(_));
                (Err(error.to_string()), is_lost)
            }
        };
        // Someone who goes offline did nothing wrong, and can offer it again.
        if let Err(error) = result
            && !is_lost
        {
            let reason = format!("couldn't take an update that a peer offered: {error}");
            self.monitor.report(repo, None, &reason);
        }
    }

    /// Whether this node has the packs of this state, and the state or a newer one.
    fn has_all(&self, state: &State) -> bool {
        let stored = self.store.state(state.repo);
        let has = |&pack: &PackId| matches!(self.store.manifest(state.repo, pack), Ok(Some(_)));
        matches!(stored, Ok(Some(stored)) if stored.number >= state.number)
            && state.packs.iter().all(has)
    }

    /// Takes a state that this node has held back, and offers it to others from now on. This
    /// downloads what nobody else knows to be here, and then doesn't need it.
    async fn take_own(
        &self,
        records: &Records,
        state: &State,
        offered: &State,
        from: &mut (impl Packs + Send),
    ) -> Result<(), String> {
        let mut packs = fetch::new_packs(state, None);
        packs.retain(|pack| !offered.packs.contains(pack));
        self.collect(&packs, from).await?;
        let released = self.store.release(state.repo, records);
        released.map_err(|e| e.to_string())
    }

    pub(crate) fn transport(&self, repo: RepoId, purpose: Purpose) -> Monitored<T> {
        Monitored {
            transport: self.transport.clone(),
            monitor: self.monitor.clone(),
            repo,
            purpose,
        }
    }
}

/// Tells when others can reach an address, as in `Host`.
pub(crate) type Reachable = tokio::sync::watch::Receiver<bool>;

/// What this node offers of a repo in the store.
struct Stored {
    store: Arc<Store>,
    repo: RepoId,
}

impl Stored {
    /// Whether a pack is only in a state that this node doesn't offer yet. Someone who got that
    /// state could otherwise find out who made it.
    fn is_held_back(&self, pack: PackId) -> io::Result<bool> {
        let held_back = self.store.held_back(self.repo)?;
        Ok(held_back.is_some_and(|(_, offered)| !offered.packs.contains(&pack)))
    }
}

impl Source for Stored {
    fn records(&self) -> io::Result<Records> {
        if let Some((offered, _)) = self.store.held_back(self.repo)? {
            return Ok(offered);
        }
        let records = self.store.records(self.repo)?;
        records.ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
        let official = match self.is_held_back(pack)? {
            true => None,
            false => self.store.manifest(self.repo, pack)?,
        };
        match official {
            None => self.store.patch_manifest(self.repo, pack),
            manifest => Ok(manifest),
        }
    }

    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        let official = match self.is_held_back(pack)? {
            true => None,
            false => self.store.chunk(self.repo, pack, index)?,
        };
        match official {
            None => self.store.patch_chunk(self.repo, pack, index),
            chunk => Ok(chunk),
        }
    }

    fn patches(&self) -> io::Result<Vec<PatchId>> {
        self.store.patches(self.repo)
    }

    fn patch(&self, patch: PatchId) -> io::Result<Option<Vec<u8>>> {
        self.store.patch(self.repo, patch)
    }
}

/// A repo in the store, for the nodes that connect to its address.
pub(crate) struct Served<T> {
    pub syncer: Arc<Syncer<T>>,
    pub repo: RepoId,
}

impl<T> Served<T> {
    fn stored(&self) -> Stored {
        Stored {
            store: self.syncer.store.clone(),
            repo: self.repo,
        }
    }
}

impl<T: Transport> Source for Served<T> {
    fn records(&self) -> io::Result<Records> {
        self.stored().records()
    }

    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
        self.stored().manifest(pack)
    }

    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        self.stored().chunk(pack, index)
    }

    fn patches(&self) -> io::Result<Vec<PatchId>> {
        self.stored().patches()
    }

    fn patch(&self, patch: PatchId) -> io::Result<Option<Vec<u8>>> {
        self.stored().patch(patch)
    }

    fn peers(&self) -> Vec<String> {
        let peers = self.syncer.contacts.to_share(self.repo);
        peers.iter().map(OnionAddress::to_string).collect()
    }

    fn announced(&self, peer: OnionAddress) {
        let (syncer, repo) = (self.syncer.clone(), self.repo);
        tokio::spawn(async move { syncer.check(repo, peer).await });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn nothing_ever_happens_at_a_fixed_time() {
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        let times = Times::NORMAL;
        let after_sync: Vec<_> = (0..1000).map(|_| times.after_sync()).collect();
        let after_start: Vec<_> = (0..1000).map(|_| times.after_start()).collect();
        let submitted: Vec<_> = (0..1000).map(|_| times.after_submission()).collect();
        let late: Vec<_> = (0..1000).map(|_| times.late()).collect();
        for (waits, min, max) in [
            (after_sync, 20, 40),
            (after_start, 0, 20),
            (submitted, 5, 60),
            (late, 5, 20),
        ] {
            let (min, max) = (minutes(min), minutes(max));
            assert!(waits.iter().all(|wait| (min..=max).contains(wait)));
            // They are spread over the whole range.
            assert!(waits.iter().any(|&wait| wait < min + minutes(2)));
            assert!(waits.iter().any(|&wait| wait > max - minutes(2)));
        }
        assert_eq!(
            times.to_string(),
            "Each repo syncs up to 20m after the daemon starts, then 20m to 40m after each sync.\nA patch is sent 5m to 1h after it is submitted."
        );
    }

    #[cfg(feature = "test-transport")]
    pub(crate) mod between_nodes {
        use std::collections::BTreeMap;
        use std::fs::File;
        use std::io::Write;
        use std::path::Path;
        use std::time::Instant;

        use futures::StreamExt;
        use gittorrent_core::identity::{Identity, Nickname};
        use gittorrent_core::records::{Genesis, Patch};
        use gittorrent_net::loopback::Loopback;
        use gittorrent_net::protocol::Offered;
        use tempfile::TempDir;

        use super::*;
        use crate::sending::Spread;

        /// Offers a repo to others.
        struct Peer {
            store: Store,
            repo: RepoId,
        }

        impl Source for Peer {
            fn records(&self) -> io::Result<Records> {
                Ok(self.store.records(self.repo)?.unwrap())
            }

            fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
                self.store.manifest(self.repo, pack)
            }

            fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
                self.store.chunk(self.repo, pack, index)
            }
        }

        /// Alice and Bob, who both have the first state of her repo.
        pub(crate) struct Nodes {
            pub dir: TempDir,
            pub alice: Identity,
            pub state: State,
            bob: Syncer<Loopback>,
        }

        fn pack(contents: &[u8]) -> (Manifest, File) {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(contents).unwrap();
            (Manifest::of(contents).unwrap(), file)
        }

        fn loopback(dir: &Path, node: &str) -> Loopback {
            Loopback {
                network: dir.to_owned(),
                node: node.into(),
            }
        }

        /// Stores the first state of a new repo, which Bob got from Alice's node.
        fn share(dir: &Path, founder: &Identity) -> State {
            let genesis = Genesis::generate(founder.public_key()).unwrap();
            let state = State {
                repo: genesis.id(),
                number: 1,
                default_branch: "refs/heads/main".to_owned(),
                refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
                packs: vec![pack(b"first").0.id()],
            };
            let records = Records::new(&genesis, &state, founder);
            let address = loopback(dir, "alice").host(state.repo).unwrap().address;
            for (node, peers) in [("alice", &[][..]), ("bob", &[address])] {
                let store = Store::new(&dir.join(node));
                let mut packs = [pack(b"first")];
                store.add(state.repo, &records, &mut packs, peers).unwrap();
            }
            state
        }

        pub(crate) fn syncer(dir: &Path, node: &str) -> Syncer<Loopback> {
            let data_dir = dir.join(node);
            let store = Arc::new(Store::new(&data_dir));
            Syncer {
                contacts: Arc::new(Contacts::new(store.clone())),
                store,
                data_dir,
                transport: Arc::new(loopback(dir, node)),
                monitor: Arc::default(),
                waits: Waits {
                    retry: Duration::from_secs(1),
                    pause: Duration::from_millis(10),
                    // Long enough that a busy computer doesn't look like a peer that is stuck.
                    slow: Duration::from_millis(500),
                    stall: Duration::from_millis(1500),
                    give_up: Duration::from_secs(4),
                },
                times: Times::NORMAL,
                syncs: Mutex::default(),
                checks: Semaphore::new(MAX_CHECKS),
                taking: Semaphore::new(MAX_TAKEN),
                sending: Mutex::default(),
            }
        }

        /// Serves a repo as the daemon does. Returns its address.
        pub(crate) fn serve(syncer: &Arc<Syncer<Loopback>>, repo: RepoId) -> OnionAddress {
            let mut host = syncer.transport.host(repo).unwrap();
            let address = host.address;
            if syncer.store.state(repo).unwrap().is_some() {
                syncer.store.set_address(repo, address).unwrap();
            }
            let syncer = syncer.clone();
            tokio::spawn(async move {
                let served = Served { syncer, repo };
                while let Some(mut stream) = host.connections.next().await {
                    let result = protocol::serve(&mut stream, repo, &served).await;
                    match result {
                        Ok(Some(Offered::State(number))) => {
                            served.syncer.take(&mut stream, repo, number).await;
                        }
                        Ok(Some(Offered::Patch(patch))) => {
                            served.syncer.take_patch(&mut stream, repo, patch).await;
                        }
                        Ok(None) | Err(_) => {}
                    }
                }
            });
            address
        }

        impl Nodes {
            pub fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
                let state = share(dir.path(), &alice);
                let bob = syncer(dir.path(), "bob");
                Self {
                    dir,
                    alice,
                    state,
                    bob,
                }
            }

            fn alices_store(&self) -> Store {
                Store::new(&self.dir.path().join("alice"))
            }

            /// Publishes a new state with one more pack, and offers it to others.
            pub fn publish(&mut self, contents: &[u8]) {
                self.push(contents);
                let store = self.alices_store();
                let records = store.records(self.state.repo).unwrap().unwrap();
                store.release(self.state.repo, &records).unwrap();
            }

            /// Publishes one that her node holds back.
            pub fn push(&mut self, contents: &[u8]) {
                let mut packs = [pack(contents)];
                self.state.number += 1;
                self.state.packs.push(packs[0].0.id());
                let store = self.alices_store();
                let old = store.records(self.state.repo).unwrap().unwrap();
                let signed = self.state.sign(&self.alice);
                let updated = store.publish(self.state.repo, &old, signed, &mut packs);
                assert!(updated.unwrap());
            }

            fn serve(&self) -> tokio::task::JoinHandle<()> {
                self.serve_repo(self.state.repo)
            }

            fn serve_repo(&self, repo: RepoId) -> tokio::task::JoinHandle<()> {
                let mut host = loopback(self.dir.path(), "alice").host(repo).unwrap();
                let store = self.alices_store();
                tokio::spawn(async move {
                    let peer = Peer { store, repo };
                    while let Some(mut stream) = host.connections.next().await {
                        let _ = protocol::serve(&mut stream, repo, &peer).await;
                    }
                })
            }

            async fn sync(&self) -> Option<Result<(), String>> {
                self.bob.sync(self.state.repo).await
            }

            fn alices_file(&self, name: &str) -> PathBuf {
                let folder = self.dir.path().join("alice/repos");
                folder.join(self.state.repo.to_string()).join(name)
            }

            /// Makes Alice's node offer the state that is signed here, such as an old one.
            /// Returns the one that it offered before.
            fn offer_state(&self, signed: &[u8]) -> Vec<u8> {
                let path = self.alices_file("state");
                let before = std::fs::read(&path).unwrap();
                std::fs::write(path, signed).unwrap();
                before
            }

            /// Damages the pack that was published last, or repairs it.
            fn write_last_pack(&self, contents: &[u8]) {
                let pack = self.state.packs.last().unwrap();
                std::fs::write(self.alices_file(&format!("packs/{pack}.pack")), contents).unwrap();
            }

            pub fn bobs_number(&self) -> u64 {
                let state = self.bob.store.state(self.state.repo).unwrap();
                state.unwrap().number
            }
        }

        #[tokio::test]
        async fn a_sync_gets_every_state_that_was_missed_and_its_packs() {
            let mut nodes = Nodes::new();
            let _serving = nodes.serve();
            assert_eq!(nodes.sync().await, Some(Ok(())));
            assert_eq!(nodes.bobs_number(), 1);

            nodes.publish(b"second");
            nodes.publish(b"third");
            assert_eq!(nodes.sync().await, Some(Ok(())));
            let (store, repo) = (&nodes.bob.store, nodes.state.repo);
            assert_eq!(store.state(repo).unwrap().as_ref(), Some(&nodes.state));
            for (&pack, contents) in nodes.state.packs.iter().zip(["first", "second", "third"]) {
                let chunk = store.chunk(repo, pack, 0).unwrap().unwrap();
                assert_eq!(chunk, contents.as_bytes());
                assert!(store.manifest(repo, pack).unwrap().is_some());
            }
            // Git still has only the first one.
            assert_eq!(store.fetched(repo).unwrap().unwrap().number, 1);
        }

        #[tokio::test]
        async fn a_sync_that_fails_changes_nothing_and_says_why() {
            let mut nodes = Nodes::new();
            let repo = nodes.state.repo;
            nodes.publish(b"second");
            let error = nodes.sync().await.unwrap().unwrap_err();
            assert!(error.contains("couldn't reach anyone"), "{error}");

            // Alice lost the new pack.
            let folder = nodes.dir.path().join("alice/repos").join(repo.to_string());
            let pack = format!("packs/{}.pack", nodes.state.packs[1]);
            std::fs::write(folder.join(pack), "wrong").unwrap();
            let _serving = nodes.serve();
            let error = nodes.sync().await.unwrap().unwrap_err();
            assert!(error.contains("a chunk doesn't match"), "{error}");
            assert_eq!(nodes.bobs_number(), 1);
            assert_eq!(nodes.bob.store.fetched(repo).unwrap(), None);
            // No part of the download is left.
            assert_eq!(nodes.bob.data_dir.read_dir().unwrap().count(), 1);
        }

        #[tokio::test]
        async fn an_older_state_than_the_stored_one_is_ignored() {
            let mut nodes = Nodes::new();
            let _serving = nodes.serve();
            let first = std::fs::read(nodes.alices_file("state")).unwrap();
            nodes.publish(b"second");
            assert_eq!(nodes.sync().await, Some(Ok(())));
            nodes.offer_state(&first);

            let repo = nodes.state.repo;
            let peers = nodes.bob.store.peers(repo).unwrap();
            let url = RepoUrl { repo, peers };
            // The second one is the same node after a restart.
            for bob in [&nodes.bob, &syncer(nodes.dir.path(), "bob")] {
                // This is normal, because others can sync later.
                assert_eq!(bob.sync(repo).await, Some(Ok(())));
                assert_eq!(nodes.bobs_number(), 2);
                let doubt = bob.fetch_records(&url).await.unwrap_err();
                let Doubt::PeersBehind(reason) = doubt else {
                    panic!("{doubt:?}")
                };
                let expected =
                    "only the older official state number 1, so this computer keeps number 2";
                assert!(reason.contains(expected), "{reason}");
                assert!(bob.monitor.activity().problems.is_empty());
            }
        }

        #[tokio::test]
        async fn a_state_that_was_seen_is_remembered_even_without_its_packs() {
            let mut nodes = Nodes::new();
            let _serving = nodes.serve();
            let repo = nodes.state.repo;
            let mut signed = Vec::new();
            for contents in [&b"second"[..], b"third"] {
                nodes.publish(contents);
                signed.push(std::fs::read(nodes.alices_file("state")).unwrap());
            }
            nodes.write_last_pack(b"wrong");
            let error = nodes.sync().await.unwrap().unwrap_err();
            assert!(error.contains("a chunk doesn't match"), "{error}");
            assert_eq!(nodes.bobs_number(), 1);

            // This one is newer than what Bob has, but he knows that it is old.
            let third = nodes.offer_state(&signed[0]);
            assert_eq!(third, signed[1]);
            for bob in [&nodes.bob, &syncer(nodes.dir.path(), "bob")] {
                let error = bob.sync(repo).await.unwrap().unwrap_err();
                let expected = "only the older official state number 2, but this computer has already seen number 3";
                assert!(error.contains(expected), "{error}");
                assert_eq!(nodes.bobs_number(), 1);
            }

            nodes.offer_state(&third);
            nodes.write_last_pack(b"third");
            assert_eq!(nodes.sync().await, Some(Ok(())));
            assert_eq!(nodes.bobs_number(), 3);
        }

        #[tokio::test]
        async fn a_copy_counts_only_if_a_peer_has_the_newest_state_now() {
            let mut nodes = Nodes::new();
            let repo = nodes.state.repo;
            let alice = Arc::new(syncer(nodes.dir.path(), "alice"));
            let assert_none = async |reason: &str| {
                let error = alice.find_copies(repo).await.unwrap_err();
                assert!(error.contains(reason), "{error}");
            };
            assert_none("doesn't know anyone else").await;

            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let address = bob.transport.host(repo).unwrap().address;
            alice.contacts.answered(repo, address);
            assert_none("couldn't reach anyone").await;
            assert_eq!(serve(&bob, repo), address);
            assert_eq!(alice.find_copies(repo).await, Ok(vec![address]));

            let first = alice.store.records(repo).unwrap().unwrap();
            nodes.publish(b"second");
            assert_none("only the older official state number 1, but this node has number 2").await;
            // One that has even more is as good.
            let second = nodes.offer_state(&first.state);
            let mut packs = [pack(b"second")];
            assert!(bob.store.update(repo, &first, second, &mut packs).unwrap());
            assert_eq!(alice.find_copies(repo).await, Ok(vec![address]));

            // Two pushes at the same time can both have made a second state.
            let mut state = nodes.state.clone();
            state
                .refs
                .insert("refs/heads/side".to_owned(), "b".repeat(40));
            nodes.offer_state(&state.sign(&nodes.alice));
            assert_none("a different official state number 2").await;

            alice.store.remove(repo).unwrap();
            assert_none("doesn't have that repo").await;
        }

        #[tokio::test]
        async fn what_is_published_is_given_to_a_peer_that_is_online() {
            let mut nodes = Nodes::new();
            nodes.publish(b"second");
            let repo = nodes.state.repo;
            let alice = Arc::new(syncer(nodes.dir.path(), "alice"));
            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let url = |peers: &[OnionAddress]| RepoUrl {
                repo,
                peers: peers.to_vec(),
            };
            // Nobody is known, and then nobody is online.
            let nobody = Ok(Spread::NobodyThere);
            assert_eq!(alice.spread_update(&url(&[])).await, nobody);
            let offline = loopback(nodes.dir.path(), "carol").host(repo).unwrap();
            let offline = offline.address;
            alice.contacts.answered(repo, offline);
            assert_eq!(alice.spread_update(&url(&[])).await, nobody);
            assert_eq!(nodes.bobs_number(), 1);

            let address = serve(&bob, repo);
            alice.contacts.answered(repo, address);
            let elsewhere = Ok(Spread::Elsewhere);
            assert_eq!(alice.spread_update(&url(&[])).await, elsewhere);
            assert_eq!(nodes.bobs_number(), 2);
            let chunk = bob.store.chunk(repo, nodes.state.packs[1], 0).unwrap();
            assert_eq!(chunk.unwrap(), b"second");
            // Bob connected to nobody for this, and there is nothing left to give.
            assert!(bob.monitor.activity().circuits.is_empty());
            assert_eq!(alice.spread_update(&url(&[])).await, elsewhere);

            // An address in the URL is enough.
            nodes.publish(b"third");
            alice.contacts.remove(repo, address);
            assert_eq!(alice.spread_update(&url(&[address])).await, elsewhere);
            assert_eq!(nodes.bobs_number(), 3);
            assert!(bob.monitor.activity().problems.is_empty());
            // No part of a download is left.
            assert_eq!(bob.data_dir.read_dir().unwrap().count(), 1);
        }

        #[tokio::test]
        async fn an_offer_is_declined_unless_it_is_newer() {
            let mut nodes = Nodes::new();
            nodes.publish(b"second");
            let _serving = nodes.serve();
            assert_eq!(nodes.sync().await, Some(Ok(())));
            let repo = nodes.state.repo;
            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let address = serve(&bob, repo);
            let mallory = loopback(nodes.dir.path(), "mallory");
            for (number, is_newer) in [(1, false), (2, false), (3, true)] {
                let mut stream = mallory.connect(address).await.unwrap();
                let accepted = protocol::offer(&mut stream, repo, Offered::State(number)).await;
                assert_eq!(accepted.unwrap(), is_newer, "{number}");
            }
            // Nor does it take more than a few at once.
            let _permits = bob.taking.acquire_many(MAX_TAKEN as u32).await.unwrap();
            let mut stream = mallory.connect(address).await.unwrap();
            let accepted = protocol::offer(&mut stream, repo, Offered::State(3)).await;
            assert!(!accepted.unwrap());
        }

        #[tokio::test]
        async fn an_offer_cant_hide_a_newer_state_that_was_seen() {
            let mut nodes = Nodes::new();
            let repo = nodes.state.repo;
            nodes.publish(b"second");
            let second = std::fs::read(nodes.alices_file("state")).unwrap();
            nodes.publish(b"third");
            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let third = nodes.alices_store().records(repo).unwrap().unwrap();
            bob.store.see(repo, &third).unwrap();
            let address = serve(&bob, repo);
            let mallory = loopback(nodes.dir.path(), "mallory");
            let mut stream = mallory.connect(address).await.unwrap();
            assert!(
                !protocol::offer(&mut stream, repo, Offered::State(2))
                    .await
                    .unwrap()
            );

            // This one claims to have the newest, and then sends an old one.
            nodes.offer_state(&second);
            let mut stream = mallory.connect(address).await.unwrap();
            assert!(
                protocol::offer(&mut stream, repo, Offered::State(3))
                    .await
                    .unwrap()
            );
            let store = nodes.alices_store();
            let _ = protocol::serve(&mut stream, repo, &Peer { store, repo }).await;
            let start = Instant::now();
            let problem = loop {
                if let Some(problem) = bob.monitor.activity().problems.pop() {
                    break problem.reason;
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                sleep(Duration::from_millis(1)).await;
            };
            assert!(problem.contains("already seen number 3"), "{problem}");
            assert_eq!(nodes.bobs_number(), 1);
        }

        #[tokio::test]
        async fn an_offered_state_that_isnt_genuine_changes_nothing() {
            let mut nodes = Nodes::new();
            nodes.publish(b"second");
            let repo = nodes.state.repo;
            let folder = nodes.dir.path().join("alice/repos").join(repo.to_string());
            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let address = serve(&bob, repo);
            let offer = async || {
                let mallory = loopback(nodes.dir.path(), "mallory");
                let mut stream = mallory.connect(address).await.unwrap();
                assert!(
                    protocol::offer(&mut stream, repo, Offered::State(2))
                        .await
                        .unwrap()
                );
                let store = nodes.alices_store();
                let _ = protocol::serve(&mut stream, repo, &Peer { store, repo }).await;
            };
            let problem = async || {
                loop {
                    if let Some(problem) = bob.monitor.activity().problems.pop() {
                        break problem;
                    }
                    sleep(Duration::from_millis(1)).await;
                }
            };

            // The pack isn't the one that Alice signed.
            let pack = folder.join(format!("packs/{}.pack", nodes.state.packs[1]));
            std::fs::write(pack, "wrong").unwrap();
            offer().await;
            let found = problem().await;
            // Tor doesn't tell whose connection it was.
            assert_eq!((found.repo, found.peer), (repo, None));
            let expected = "couldn't take an update that a peer offered: a chunk doesn't match";
            assert!(found.reason.starts_with(expected), "{}", found.reason);
            assert_eq!(nodes.bobs_number(), 1);
            assert_eq!(bob.data_dir.read_dir().unwrap().count(), 1);
        }

        #[tokio::test]
        async fn a_state_that_is_held_back_is_never_shown_to_others() {
            let mut nodes = Nodes::new();
            let repo = nodes.state.repo;
            let first = nodes.state.clone();
            nodes.push(b"second");
            let alice = Arc::new(syncer(nodes.dir.path(), "alice"));
            let served = Served {
                syncer: alice.clone(),
                repo,
            };
            let offered = || served.records().unwrap().verify(repo).unwrap();
            let has = |pack: PackId| {
                let found = served.manifest(pack).unwrap().is_some();
                assert_eq!(served.chunk(pack, 0).unwrap().is_some(), found);
                found
            };
            let new = nodes.state.packs[1];
            assert_eq!(offered(), first);
            assert!(has(first.packs[0]) && !has(new));

            // An offer isn't answered in another way than by someone who doesn't have it.
            let address = serve(&alice, repo);
            let mallory = loopback(nodes.dir.path(), "mallory");
            let offer = async |number| {
                let mut stream = mallory.connect(address).await.unwrap();
                let offered = Offered::State(number);
                let accepted = protocol::offer(&mut stream, repo, offered).await;
                (stream, accepted.unwrap())
            };
            assert!(!offer(1).await.1);
            let (stream, accepted) = offer(2).await;
            assert!(accepted);
            drop(stream);

            // It even downloads the pack, and then others can know that it has it.
            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let old = bob.store.records(repo).unwrap().unwrap();
            let records = alice.store.records(repo).unwrap().unwrap();
            let mut packs = [pack(b"second")];
            let signed = records.state.clone();
            assert!(bob.store.update(repo, &old, signed, &mut packs).unwrap());
            let (mut stream, accepted) = offer(2).await;
            assert!(accepted);
            let asked = Mutex::new(Vec::new());
            let source = Counted {
                peer: Peer {
                    store: Store::new(&bob.data_dir),
                    repo,
                },
                asked: &asked,
            };
            let _ = protocol::serve(&mut stream, repo, &source).await;
            let start = Instant::now();
            while offered().number != 2 {
                assert!(start.elapsed() < Duration::from_secs(10));
                sleep(Duration::from_millis(1)).await;
            }
            assert!(has(new));
            assert_eq!(*asked.lock().unwrap(), [new]);
            assert!(!offer(2).await.1);
        }

        /// Remembers the packs of which it was asked for a chunk.
        struct Counted<'a> {
            peer: Peer,
            asked: &'a Mutex<Vec<PackId>>,
        }

        impl Source for Counted<'_> {
            fn records(&self) -> io::Result<Records> {
                self.peer.records()
            }

            fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
                self.peer.manifest(pack)
            }

            fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
                self.asked.lock().unwrap().push(pack);
                self.peer.chunk(pack, index)
            }
        }

        /// Signs a patch of someone who isn't a maintainer, with this as its pack.
        pub(crate) fn sign_patch(
            repo: RepoId,
            base: &[String],
            pack: PackId,
        ) -> (PatchId, Vec<u8>) {
            let carol = Identity::generate(Nickname::parse("carol").unwrap()).unwrap();
            let patch = Patch {
                repo,
                author: carol.public_key(),
                random: [1; 32],
                revision: 1,
                nickname: "carol".to_owned(),
                title: "Title".to_owned(),
                day: 1,
                base: base.to_vec(),
                head: "b".repeat(40),
                pack,
            };
            (patch.id(), patch.sign(&carol))
        }

        /// Offers this patch, and sends `content` instead of `pack`. Returns whether the node
        /// wanted it.
        async fn offer_patch(
            nodes: &Nodes,
            address: OnionAddress,
            (id, signed): (PatchId, Vec<u8>),
            pack: &[u8],
            content: Vec<u8>,
        ) -> bool {
            struct Mallory(PatchId, Vec<u8>, Manifest, Vec<u8>);
            impl Source for Mallory {
                fn records(&self) -> io::Result<Records> {
                    Err(io::ErrorKind::NotFound.into())
                }
                fn manifest(&self, _: PackId) -> io::Result<Option<Manifest>> {
                    Ok(Some(self.2.clone()))
                }
                fn chunk(&self, _: PackId, _: usize) -> io::Result<Option<Vec<u8>>> {
                    Ok(Some(self.3.clone()))
                }
                fn patch(&self, id: PatchId) -> io::Result<Option<Vec<u8>>> {
                    Ok((id == self.0).then(|| self.1.clone()))
                }
            }
            let repo = nodes.state.repo;
            let mallory = loopback(nodes.dir.path(), "mallory");
            let mut stream = mallory.connect(address).await.unwrap();
            let offered = protocol::offer(&mut stream, repo, Offered::Patch(id)).await;
            let accepted = offered.unwrap();
            if accepted {
                let source = Mallory(id, signed, Manifest::of(pack).unwrap(), content);
                let _ = protocol::serve(&mut stream, repo, &source).await;
            }
            accepted
        }

        /// Waits until this node reports a problem.
        async fn problem(syncer: &Syncer<Loopback>) -> gittorrent_net::monitor::Problem {
            let start = Instant::now();
            loop {
                if let Some(problem) = syncer.monitor.activity().problems.pop() {
                    return problem;
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                sleep(Duration::from_millis(1)).await;
            }
        }

        #[tokio::test]
        async fn an_offered_patch_that_was_altered_is_refused_with_a_reason() {
            // This is what git makes if there is nothing in it.
            let empty = b"PACK\0\0\0\x02\0\0\0\0\x02\x9d\x08\x82\x3b\xd8\xa8\xea\xb5\x10\xad\x6a\xc7\x5c\x82\x3c\xfd\x3e\xd3\x1e";
            let invalid = "it sent a patch that isn't a valid one for this repo, or that was changed after its author signed it";
            type Alter = fn(&mut (PatchId, Vec<u8>), &mut Vec<u8>, RepoId);
            let alters: [(Alter, Option<&str>); 6] = [
                (
                    |(_, signed), _, _| *signed.last_mut().unwrap() ^= 1,
                    Some(invalid),
                ),
                (|(_, signed), _, _| signed.truncate(10), Some(invalid)),
                // Another genuine patch than the one that was offered.
                (
                    |(_, signed), _, repo| {
                        let pack = Manifest::of(&b""[..]).unwrap().id();
                        *signed = sign_patch(repo, &[], pack).1;
                    },
                    Some(invalid),
                ),
                (
                    |_, content, _| content[0] ^= 1,
                    Some("a chunk doesn't match its manifest"),
                ),
                // Nothing was altered, but the pack has none of its commits.
                (
                    |_, _, _| {},
                    Some("it sent a patch that lacks the commit bbbbbbbbbbbb"),
                ),
                // It builds on something that isn't official, or not yet.
                (
                    |patch, _, repo| {
                        let pack = Manifest::of(&b""[..]).unwrap().id();
                        *patch = sign_patch(repo, &["a".repeat(40)], pack);
                    },
                    None,
                ),
            ];
            for (alter, reason) in alters {
                let nodes = Nodes::new();
                let repo = nodes.state.repo;
                let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
                // Otherwise, his node couldn't read which commits are official.
                let pack = bob.store.pack_path(repo, nodes.state.packs[0]);
                std::fs::write(pack, empty).unwrap();
                let address = serve(&bob, repo);
                let id = Manifest::of(&empty[..]).unwrap().id();
                let mut patch = sign_patch(repo, &[], id);
                let mut content = empty.to_vec();
                alter(&mut patch, &mut content, repo);
                assert!(offer_patch(&nodes, address, patch, empty, content).await);
                if let Some(reason) = reason {
                    let problem = problem(&bob).await;
                    // Tor doesn't tell whose connection it was.
                    assert_eq!((problem.repo, problem.peer), (repo, None));
                    let expected = format!("refused a patch that a peer offered: {reason}");
                    assert_eq!(problem.reason, expected);
                } else {
                    // Whoever sent that did nothing wrong.
                    assert!(bob.monitor.activity().problems.is_empty());
                }
                assert_eq!(bob.store.patches(repo).unwrap(), []);
                assert_eq!(nodes.bobs_number(), 1);
                // No part of a download is left.
                assert_eq!(bob.data_dir.read_dir().unwrap().count(), 1);
            }
        }

        #[tokio::test]
        async fn an_offer_of_a_patch_is_declined_if_there_is_no_need_for_it() {
            let nodes = Nodes::new();
            let repo = nodes.state.repo;
            let bob = Arc::new(syncer(nodes.dir.path(), "bob"));
            let address = serve(&bob, repo);
            let mut pack = pack(b"patch");
            let (id, signed) = sign_patch(repo, &[], pack.0.id());
            let mallory = loopback(nodes.dir.path(), "mallory");
            let is_wanted = async || {
                let mut stream = mallory.connect(address).await.unwrap();
                let offered = protocol::offer(&mut stream, repo, Offered::Patch(id)).await;
                offered.unwrap()
            };
            assert!(is_wanted().await);
            // Nor does it take more than a few at once.
            let permits = bob.taking.acquire_many(MAX_TAKEN as u32).await.unwrap();
            assert!(!is_wanted().await);
            drop(permits);
            assert!(is_wanted().await);
            assert_eq!(bob.store.add_patch(repo, &signed, &mut pack).unwrap(), id);
            assert!(!is_wanted().await);
        }

        #[tokio::test]
        async fn a_peer_that_lists_a_bad_patch_is_dropped() {
            let nodes = Nodes::new();
            let repo = nodes.state.repo;
            let alice = Arc::new(syncer(nodes.dir.path(), "alice"));
            let mut pack = pack(b"patch");
            let (id, signed) = sign_patch(repo, &[], pack.0.id());
            alice.store.add_patch(repo, &signed, &mut pack).unwrap();
            let path = nodes.alices_file(&format!("patches/{id}"));
            let mut changed = signed.clone();
            *changed.last_mut().unwrap() ^= 1;
            std::fs::write(path, changed).unwrap();
            let address = serve(&alice, repo);

            nodes.bob.contacts.answered(repo, address);
            assert_eq!(nodes.bob.contacts.to_share(repo), [address]);
            let url = RepoUrl {
                repo,
                peers: vec![address],
            };
            let answered = tokio::sync::Notify::new();
            nodes.bob.get_patches(&url, &answered).await;
            let problem = problem(&nodes.bob).await;
            assert_eq!((problem.repo, problem.peer), (repo, Some(address)));
            assert!(problem.reason.contains("isn't a valid one"));
            assert_eq!(nodes.bob.contacts.to_share(repo), []);
            assert_eq!(nodes.bob.store.patches(repo).unwrap(), []);
            // Nobody waits for such an answer.
            let waited = tokio::time::timeout(Duration::from_millis(20), answered.notified());
            assert!(waited.await.is_err());
        }

        #[tokio::test]
        async fn nodes_find_each_other_through_one_that_they_both_know() {
            let nodes = Nodes::new();
            let (dir, repo) = (nodes.dir.path(), nodes.state.repo);
            let [alice, bob, carol] = ["alice", "bob", "carol"].map(|name| {
                let node = Arc::new(syncer(dir, name));
                if name == "carol" {
                    let records = nodes.alices_store().records(repo).unwrap().unwrap();
                    let address = nodes.bob.store.peers(repo).unwrap();
                    let added = node
                        .store
                        .add(repo, &records, &mut [pack(b"first")], &address);
                    added.unwrap();
                }
                node
            });
            let [at_alice, at_bob, at_carol] = [&alice, &bob, &carol].map(|node| serve(node, repo));

            bob.meet_peers(repo).await;
            // Alice makes sure that bob is really there before she names him.
            while alice.contacts.to_share(repo) != [at_bob] {
                sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(bob.contacts.to_share(repo), [at_alice]);
            carol.meet_peers(repo).await;
            assert_eq!(carol.contacts.all(repo), [at_alice, at_bob]);
            assert_eq!(carol.contacts.to_share(repo), [at_alice]);
            // Next, she tells bob about herself.
            carol.meet_peers(repo).await;
            while !bob.contacts.to_share(repo).contains(&at_carol) {
                sleep(Duration::from_millis(1)).await;
            }
            // After a restart, they still know each other.
            assert_eq!(bob.store.known_peers(repo).unwrap().len(), 2);
        }

        #[tokio::test]
        async fn an_address_that_doesnt_have_the_repo_is_never_named_to_others() {
            let nodes = Nodes::new();
            let (dir, repo) = (nodes.dir.path(), nodes.state.repo);
            let bob = Arc::new(syncer(dir, "bob"));
            let at_bob = serve(&bob, repo);
            // One is offline, and one has something else.
            let offline = loopback(dir, "offline").host(repo).unwrap().address;
            let other = share(dir, &nodes.alice).repo;
            let alice = Arc::new(syncer(dir, "alice"));
            let at_other = serve(&alice, other);

            let mallory = loopback(dir, "mallory");
            for bad in [offline, at_other, at_bob] {
                let mut stream = mallory.connect(at_bob).await.unwrap();
                protocol::announce(&mut stream, repo, bad).await.unwrap();
                bob.check(repo, bad).await;
                assert_eq!(bob.contacts.to_share(repo), [], "{bad}");
            }
            assert!(!bob.contacts.all(repo).contains(&at_other));
        }

        #[tokio::test]
        async fn a_peer_is_forgotten_only_if_others_can_be_reached() {
            let nodes = Nodes::new();
            let (dir, repo) = (nodes.dir.path(), nodes.state.repo);
            let bob = &nodes.bob;
            let offline = loopback(dir, "carol").host(repo).unwrap().address;
            bob.contacts.answered(repo, offline);
            for _ in 0..4 {
                bob.meet_peers(repo).await;
            }
            assert!(bob.contacts.all(repo).contains(&offline));
            let _serving = nodes.serve();
            for _ in 0..4 {
                bob.meet_peers(repo).await;
            }
            assert!(!bob.contacts.all(repo).contains(&offline));
        }

        #[tokio::test]
        async fn a_repo_that_is_published_here_isnt_synced() {
            let mut nodes = Nodes::new();
            let _serving = nodes.serve();
            nodes.publish(b"second");
            nodes.bob.store.set_published(nodes.state.repo).unwrap();
            assert_eq!(nodes.sync().await, None);
            assert_eq!(nodes.bobs_number(), 1);
            assert!(nodes.bob.monitor.activity().circuits.is_empty());
        }

        #[tokio::test]
        async fn a_repo_syncs_again_and_again_and_remembers_the_last_time() {
            let mut nodes = Nodes::new();
            nodes.bob.times.min = Duration::from_millis(10);
            nodes.bob.times.max = Duration::from_millis(20);
            let repo = nodes.state.repo;
            let _serving = nodes.serve();
            let bob = Arc::new(nodes.bob);
            let syncer = bob.clone();
            let first = Duration::from_millis(300);
            let started = SystemTime::now();
            let running = tokio::spawn(async move { syncer.run(repo, first).await });
            let syncs = || bob.syncs.lock().unwrap().get(&repo).cloned();
            while syncs().is_none() {
                sleep(Duration::from_millis(1)).await;
            }
            let waiting = syncs().unwrap();
            assert_eq!(waiting.last, None);
            assert!(waiting.next.unwrap() >= started + first);

            let mut ended = Vec::new();
            while ended.len() < 3 {
                if let Some(last) = syncs().unwrap().last
                    && !ended.contains(&last.ended)
                {
                    assert_eq!(last.result, Ok(()));
                    ended.push(last.ended);
                }
                sleep(Duration::from_millis(1)).await;
            }
            assert!(ended[0] >= started + first);
            running.abort();
        }

        #[tokio::test]
        async fn two_repos_sync_at_unrelated_times_over_circuits_of_their_own() {
            let mut nodes = Nodes::new();
            let other = share(nodes.dir.path(), &nodes.alice).repo;
            let repos = [nodes.state.repo, other];
            let _serving = repos.map(|repo| nodes.serve_repo(repo));
            let (min, max) = (Duration::from_millis(50), Duration::from_millis(150));
            nodes.bob.times = Times {
                first: max,
                min,
                max,
                ..Times::NORMAL
            };
            let bob = Arc::new(nodes.bob);
            // Both begin at the same moment, as after a restart.
            let running = repos.map(|repo| {
                let syncer = bob.clone();
                tokio::spawn(async move { syncer.run(repo, min).await })
            });

            // The time from the end of each sync to the start of the next.
            let mut gaps = [Vec::new(), Vec::new()];
            let mut seen = [None, None];
            while gaps.iter().any(|gaps| gaps.len() < 10) {
                sleep(Duration::from_millis(1)).await;
                let syncs = bob.syncs.lock().unwrap().clone();
                for (index, repo) in repos.iter().enumerate() {
                    let Some(Syncs {
                        last: Some(last),
                        next: Some(next),
                    }) = syncs.get(repo)
                    else {
                        continue;
                    };
                    assert_eq!(last.result, Ok(()));
                    // Between the two changes, `next` is still that of the last sync.
                    if seen[index] != Some(*next) && *next > last.ended {
                        seen[index] = Some(*next);
                        gaps[index].push(next.duration_since(last.ended).unwrap());
                    }
                }
            }
            for task in running {
                task.abort();
            }
            for gaps in &gaps {
                // It is a little longer if this computer is busy.
                assert!(gaps.iter().all(|gap| (min..max * 2).contains(gap)));
                let spread = *gaps.iter().max().unwrap() - *gaps.iter().min().unwrap();
                assert!(spread > Duration::from_millis(10), "{gaps:?}");
            }
            let mut pairs = gaps[0].iter().zip(&gaps[1]);
            let differ = |(a, b): (&Duration, &Duration)| a.abs_diff(*b).as_millis() > 10;
            assert!(pairs.any(differ), "{gaps:?}");

            let circuits = bob.monitor.activity().circuits;
            let of = |repo: RepoId| {
                let circuits = circuits.iter().filter(move |circuit| circuit.repo == repo);
                circuits.map(|circuit| &circuit.id).collect::<Vec<_>>()
            };
            let [first, second] = repos.map(of);
            assert!(first.len() >= 10 && second.len() >= 10);
            assert!(!first.iter().any(|circuit| second.contains(circuit)));
        }
    }
}
