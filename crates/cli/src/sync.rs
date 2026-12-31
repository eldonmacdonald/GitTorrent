//! Regularly gets the newest official state of each repo that this node got from
//! others, so that it doesn't pass on an old one. It only changes what the node
//! stores, never the user's git repos.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use gittorrent_core::chunks::PackId;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::monitor::{Monitor, Monitored, Purpose};
use gittorrent_net::swarm::{self, Waits};
use gittorrent_net::transport::Transport;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use crate::daemon::without_self;
use crate::fetch;
use crate::seed::Copies;
use crate::unlocked::now;

/// How often to check whether a wait is over. Timers stop while the computer
/// sleeps.
const CHECK: Duration = Duration::from_secs(60);

/// How long to wait before each sync. The time is random and differs for each repo,
/// so that nobody can tell from it which ones are on the same node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    /// The longest wait after the daemon started.
    pub first: Duration,
    /// The shortest and longest ones after a sync.
    pub min: Duration,
    pub max: Duration,
}

impl Times {
    pub const NORMAL: Self = Self {
        first: Duration::from_secs(20 * 60),
        min: Duration::from_secs(20 * 60),
        max: Duration::from_secs(40 * 60),
    };

    /// Those that this program uses.
    pub fn current() -> Self {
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
}

impl fmt::Display for Times {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Each repo syncs up to {} after the daemon starts, then {} to {} after each sync.",
            humantime::format_duration(self.first),
            humantime::format_duration(self.min),
            humantime::format_duration(self.max),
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

pub(crate) struct Syncer<T> {
    pub store: Arc<Store>,
    pub data_dir: PathBuf,
    pub transport: Arc<T>,
    pub monitor: Arc<Monitor>,
    pub waits: Waits,
    pub times: Times,
    pub syncs: Mutex<HashMap<RepoId, Syncs>>,
}

impl<T: Transport> Syncer<T> {
    /// Syncs a repo again and again, for the first time after `wait`.
    pub async fn run(&self, repo: RepoId, mut wait: Duration) {
        loop {
            self.wait(repo, wait).await;
            if let Some(result) = self.sync(repo).await {
                let ended = SystemTime::now();
                self.change(repo, |syncs| syncs.last = Some(Sync { ended, result }));
            }
            wait = self.times.after_sync();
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
        let transport = self.transport(repo, Purpose::GetState);
        let (new, state) = swarm::fetch_records(&transport, &url, self.waits).await?;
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
            let mut packs = fetch::new_packs(&state, None);
            packs.retain(is_missing);
            let mut copies = self.download(&url, &packs).await?;

            let (store, state) = (self.store.clone(), new.state.clone());
            let update = move || store.update_before_git(repo, &old, state, &mut copies.packs);
            let updated = spawn_blocking(update).await.map_err(|e| e.to_string())?;
            if updated.map_err(|e| e.to_string())? {
                return Ok(());
            }
            // The user fetched or pushed at the same time, so look again.
        }
    }

    async fn download(&self, url: &RepoUrl, packs: &[PackId]) -> Result<Copies, String> {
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
        let transport = self.transport(url.repo, Purpose::Download);
        let downloaded = swarm::download(&transport, url, packs, self.waits, &sender).await;
        drop(sender);
        let copies = collect.await.map_err(|e| e.to_string())?;
        // If this failed, it is also why the download did.
        let copies = copies.map_err(|e| e.to_string())?;
        downloaded?;
        Ok(copies)
    }

    fn transport(&self, repo: RepoId, purpose: Purpose) -> Monitored<T> {
        Monitored {
            transport: self.transport.clone(),
            monitor: self.monitor.clone(),
            repo,
            purpose,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syncs_are_about_half_an_hour_apart_and_never_at_a_fixed_time() {
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        let times = Times::NORMAL;
        let after_sync: Vec<_> = (0..1000).map(|_| times.after_sync()).collect();
        let after_start: Vec<_> = (0..1000).map(|_| times.after_start()).collect();
        for (waits, min, max) in [(after_sync, 20, 40), (after_start, 0, 20)] {
            let (min, max) = (minutes(min), minutes(max));
            assert!(waits.iter().all(|wait| (min..=max).contains(wait)));
            // They are spread over the whole range.
            assert!(waits.iter().any(|&wait| wait < min + minutes(2)));
            assert!(waits.iter().any(|&wait| wait > max - minutes(2)));
        }
        assert_eq!(
            times.to_string(),
            "Each repo syncs up to 20m after the daemon starts, then 20m to 40m after each sync."
        );
    }

    #[cfg(feature = "test-transport")]
    mod between_nodes {
        use std::collections::BTreeMap;
        use std::fs::File;
        use std::io::Write;
        use std::path::Path;

        use futures::StreamExt;
        use gittorrent_core::chunks::Manifest;
        use gittorrent_core::identity::{Identity, Nickname};
        use gittorrent_core::records::{Genesis, Records, State};
        use gittorrent_net::loopback::Loopback;
        use gittorrent_net::protocol::{self, Source};
        use tempfile::TempDir;

        use super::*;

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
        struct Nodes {
            dir: TempDir,
            alice: Identity,
            state: State,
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

        impl Nodes {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
                let state = share(dir.path(), &alice);
                let bob_dir = dir.path().join("bob");
                let bob = Syncer {
                    store: Arc::new(Store::new(&bob_dir)),
                    data_dir: bob_dir,
                    transport: Arc::new(loopback(dir.path(), "bob")),
                    monitor: Arc::default(),
                    waits: Waits {
                        retry: Duration::from_millis(100),
                        pause: Duration::from_millis(10),
                        slow: Duration::from_millis(50),
                        stall: Duration::from_millis(200),
                        give_up: Duration::from_millis(500),
                    },
                    times: Times::NORMAL,
                    syncs: Mutex::default(),
                };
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

            /// Publishes a new state with one more pack.
            fn publish(&mut self, contents: &[u8]) {
                let mut packs = [pack(contents)];
                self.state.number += 1;
                self.state.packs.push(packs[0].0.id());
                let store = self.alices_store();
                let old = store.records(self.state.repo).unwrap().unwrap();
                let signed = self.state.sign(&self.alice);
                let updated = store.update(self.state.repo, &old, signed, &mut packs);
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

            fn bobs_number(&self) -> u64 {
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
