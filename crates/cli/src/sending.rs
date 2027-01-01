//! Gives others what the user of this node publishes. An official update is sent at once, and
//! a patch only after a random time, so that nobody can match it to when the user is online.
//! Until someone else offers it too, this node doesn't offer it at its own address, because
//! the first node to do that would be its author's.

use std::error::Error;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::records::{PatchId, Records, RepoId};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::monitor::Purpose;
use gittorrent_net::protocol::Source;
use gittorrent_net::swarm::{self, Gift, Given};
use gittorrent_net::transport::Transport;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::time::sleep;

use crate::daemon::without_self;
use crate::local;
use crate::sync::{CHECK, Syncer};

/// How many peers to give a push or patch to. One of them is enough for others to get it.
const MAX_GIVEN: usize = 16;

/// What to tell a user who waits for that.
pub const GIVING: &str = "Giving it to others who share this repo. This can take a few minutes...";

/// What came of giving something to those who share a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Spread {
    /// At least one of them offers it to others now.
    Elsewhere,
    /// Some can be reached, but none of them is known to offer it.
    NotTaken,
    /// Nobody can be reached.
    NobodyThere,
}

/// What is being sent for one repo.
#[derive(Default)]
pub(crate) struct Sending {
    /// Tells that there is a new patch.
    submitted: Notify,
    /// Whoever has one of these is sending an update or a patch. Otherwise, a command and the
    /// daemon could send the same one twice.
    update: Mutex<()>,
    patch: Mutex<()>,
}

impl<T: Transport> Syncer<T> {
    fn sending(&self, repo: RepoId) -> Arc<Sending> {
        self.sending
            .lock()
            .unwrap()
            .entry(repo)
            .or_default()
            .clone()
    }

    /// Sends what is waiting for one repo, again and again.
    pub async fn send_all(self: &Arc<Self>, repo: RepoId) {
        tokio::join!(self.send_held_back(repo), self.send_when_due(repo));
    }

    /// Gives the newest state of a repo to its peers, including those in the URL. From then on,
    /// this node offers it too, unless there is someone who could have taken it but didn't.
    pub async fn spread_update(self: &Arc<Self>, url: &RepoUrl) -> Result<Spread, String> {
        let sending = self.sending(url.repo);
        let _turn = sending.update.lock().await;
        let records = self.store.records(url.repo).map_err(|e| e.to_string())?;
        let records = records.ok_or("this node doesn't have that repo")?;
        let state = records.verify(url.repo).map_err(|e| e.to_string())?;
        let purpose = Purpose::SendUpdate(state.number);
        let gift = Gift::State(state, records.clone());
        let spread = self.give_to_all(url, gift, purpose).await;
        // If nobody else is there, others could get it nowhere otherwise.
        if spread != Spread::NotTaken {
            let released = self.store.release(url.repo, &records);
            released.map_err(|e| e.to_string())?;
        }
        Ok(spread)
    }

    /// Gives a patch that was submitted here to the repo's peers. If nobody takes it, this
    /// tries again later.
    pub async fn send_patch(
        self: &Arc<Self>,
        repo: RepoId,
        patch: PatchId,
    ) -> Result<Spread, String> {
        let error = |e: io::Error| e.to_string();
        let sending = self.sending(repo);
        let _turn = sending.patch.lock().await;
        // Someone else may have offered it meanwhile, or a crash came before the end.
        let is_elsewhere = self.store.patch(repo, patch).map_err(error)?.is_some();
        let spread = if is_elsewhere {
            Spread::Elsewhere
        } else {
            let peers = Vec::new();
            let gift = Gift::Patch(repo, patch);
            let purpose = Purpose::SendPatch(patch);
            self.give_to_all(&RepoUrl { repo, peers }, gift, purpose)
                .await
        };
        if spread == Spread::Elsewhere {
            self.store.set_sent(repo, patch).map_err(error)?;
        } else {
            self.postpone(repo, patch).map_err(error)?;
            let reason = match spread {
                Spread::NotTaken => "took it",
                _ => "could be reached",
            };
            let reason = format!(
                "couldn't send the patch {patch} yet, because nobody who shares the repo {reason}"
            );
            self.monitor.report(repo, None, &reason);
        }
        Ok(spread)
    }

    /// Takes care of a new patch. The peers in the URL may share the repo too.
    pub fn wait_to_send(&self, url: &RepoUrl) {
        self.contacts.learn(url.repo, &url.peers);
        self.sending(url.repo).submitted.notify_one();
    }

    /// Tries again to give others an update that nobody took, or that was pushed right before
    /// this node stopped.
    async fn send_held_back(self: &Arc<Self>, repo: RepoId) {
        loop {
            if matches!(self.store.held_back(repo), Ok(Some(_))) {
                let peers = Vec::new();
                if let Err(reason) = self.spread_update(&RepoUrl { repo, peers }).await {
                    self.monitor.report(repo, None, &reason);
                }
            }
            sleep(self.times.late()).await;
        }
    }

    /// Sends each patch once it is due.
    async fn send_when_due(self: &Arc<Self>, repo: RepoId) {
        let sending = self.sending(repo);
        // Those that were due while the daemon was stopped. Sending them right away would show
        // when this node came back.
        let mut longest_delay = Duration::ZERO;
        loop {
            let wait = self.send_next(repo, longest_delay).await;
            longest_delay = CHECK;
            let wait = wait.unwrap_or_else(|reason| {
                self.monitor.report(repo, None, &reason);
                CHECK
            });
            // Timers stop while the computer sleeps, and its clock can change.
            tokio::select! {
                () = sleep(wait.min(CHECK)) => {}
                () = sending.submitted.notified() => {}
            }
        }
    }

    /// Sends the next patch if it is due. If that was longer ago than `longest_delay`, this
    /// node was stopped or asleep, so the patch waits for another random time. Returns how
    /// long to wait before the next call.
    async fn send_next(
        self: &Arc<Self>,
        repo: RepoId,
        longest_delay: Duration,
    ) -> Result<Duration, String> {
        let error = |e: io::Error| e.to_string();
        let now = SystemTime::now();
        let mut next = Duration::MAX;
        for (patch, due) in self.store.unsent_patches(repo).map_err(error)? {
            match now.duration_since(due) {
                Ok(delay) if delay > longest_delay => {
                    self.postpone(repo, patch).map_err(error)?;
                    next = Duration::ZERO;
                }
                Ok(_) => {
                    self.send_patch(repo, patch).await?;
                    // That can take minutes, and then others can be due too.
                    return Ok(Duration::ZERO);
                }
                // The clock was set back.
                Err(early) if early.duration() > self.times.patch_max => {
                    self.postpone(repo, patch).map_err(error)?;
                    next = Duration::ZERO;
                }
                Err(early) => next = next.min(early.duration()),
            }
        }
        Ok(next)
    }

    fn postpone(&self, repo: RepoId, patch: PatchId) -> io::Result<()> {
        let due = SystemTime::now() + self.times.late();
        match self.store.set_due(repo, patch, due) {
            // It was sent in the meantime.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Gives something to those who share a repo, until one of them has it. The others can
    /// still be getting it then. Each of them gets it over a path of its own.
    async fn give_to_all(self: &Arc<Self>, url: &RepoUrl, gift: Gift, purpose: Purpose) -> Spread {
        let repo = url.repo;
        let mut peers = self.contacts.all(repo);
        for peer in without_self(&self.store, url).peers {
            if !peers.contains(&peer) {
                peers.push(peer);
            }
        }
        peers.truncate(MAX_GIVEN);
        let (sender, mut results) = mpsc::channel(peers.len().max(1));
        for peer in peers {
            let (syncer, sender, gift) = (self.clone(), sender.clone(), gift.clone());
            tokio::spawn(async move {
                let transport = syncer.transport(repo, purpose);
                let source = Wrapped {
                    store: syncer.store.clone(),
                    repo,
                    patch: match gift {
                        Gift::Patch(_, patch) => Some(patch),
                        Gift::State(..) => None,
                    },
                };
                let given = swarm::give(&transport, peer, &gift, &source, syncer.waits).await;
                if given == Given::Has {
                    syncer.contacts.answered(repo, peer);
                }
                // Nobody waits for it any more if another peer was faster.
                let _ = sender.send(given).await;
            });
        }
        drop(sender);
        let mut spread = Spread::NobodyThere;
        while let Some(given) = results.recv().await {
            match given {
                Given::Has => return Spread::Elsewhere,
                Given::Refused => spread = Spread::NotTaken,
                Given::Failed => {}
            }
        }
        spread
    }
}

/// What a peer can get over the connection through which this node offers it something. That is
/// only what it was offered: anything else, such as the list of patches that this node has,
/// could show whose connection it is.
struct Wrapped {
    store: Arc<Store>,
    repo: RepoId,
    /// Without this, it is the newest state.
    patch: Option<PatchId>,
}

impl Source for Wrapped {
    fn records(&self) -> io::Result<Records> {
        let records = match self.patch {
            None => self.store.records(self.repo)?,
            Some(_) => None,
        };
        records.ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    // A patch isn't unsent any more once the first peer has it.
    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
        let Some(patch) = self.patch else {
            return self.store.manifest(self.repo, pack);
        };
        match self.store.unsent_manifest(self.repo, patch, pack)? {
            None => self.store.patch_manifest(self.repo, pack),
            manifest => Ok(manifest),
        }
    }

    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        let Some(patch) = self.patch else {
            return self.store.chunk(self.repo, pack, index);
        };
        // After the last chunk, there is none in either place.
        match self.store.unsent_chunk(self.repo, patch, pack, index)? {
            None => self.store.patch_chunk(self.repo, pack, index),
            chunk => Ok(chunk),
        }
    }

    fn patch(&self, patch: PatchId) -> io::Result<Option<Vec<u8>>> {
        if self.patch != Some(patch) {
            return Ok(None);
        }
        match self.store.unsent_patch(self.repo, patch)? {
            None => self.store.patch(self.repo, patch),
            signed => Ok(signed),
        }
    }
}

/// Sends a patch that is waiting on this node now, and returns what to tell the user. This
/// works in any folder.
pub fn send_now(data_dir: &Path, id: &str) -> Result<String, Box<dyn Error>> {
    let patch = PatchId::parse(id).ok_or(
        "that isn't a patch ID, which has 64 characters from 0 to 9 and a to f. To list the patches for the repo in this folder, run: gittorrent patch list",
    )?;
    let store = Store::new(data_dir);
    let mut is_known = false;
    for repo in store.repos()? {
        if store.patch(repo, patch)?.is_some() {
            is_known = true;
        } else if store.unsent_patch(repo, patch)?.is_some() {
            if io::stderr().is_terminal() {
                eprintln!("{GIVING}");
            }
            return match local::send_patch(data_dir, repo, patch)? {
                Spread::Elsewhere => Ok(describe_spread("patch", Spread::Elsewhere)),
                spread => Err(describe_spread("patch", spread).into()),
            };
        }
    }
    if is_known {
        return Ok("This patch isn't waiting, because another computer already has it.".to_owned());
    }
    Err("this node doesn't have a patch with that ID".into())
}

/// Says who has an update or patch now.
pub fn describe_spread(what: &str, spread: Spread) -> String {
    match (spread, what) {
        (Spread::Elsewhere, _) => format!(
            "Another computer has this {what} too now, so others can get it even while this one is off."
        ),
        (Spread::NobodyThere, "patch") => "nobody who shares this repo can be reached, so the patch is still waiting. This computer tries again within 20 minutes, and after that again and again".to_owned(),
        (Spread::NobodyThere, _) => format!(
            "Only this computer has this {what} so far, because nobody else who shares the repo can be reached. Others can get it whenever this computer is on and connected."
        ),
        (Spread::NotTaken, "patch") => "others who share this repo can be reached, but none of them took the patch, so it is still waiting. This computer tries again within 20 minutes, and after that again and again".to_owned(),
        (Spread::NotTaken, _) => format!(
            "Only this computer has this {what} so far. Others who share the repo can be reached, but none of them took it. Until one does, this computer doesn't offer it either, because that would show who made it. It tries again within 20 minutes, and after that again and again."
        ),
    }
}

/// Says when a new patch is sent.
pub fn describe_due(patch: PatchId, due: SystemTime) -> String {
    let wait = due.duration_since(SystemTime::now()).unwrap_or_default();
    let wait = match wait.as_secs().div_ceil(60) {
        0 | 1 => "within a minute".to_owned(),
        minutes => format!("in about {minutes} minutes"),
    };
    format!(
        "It will be sent to others {wait}, at {}. Until then, nobody else can see it, so that it is harder to tell when you were online. If this computer is off or offline then, it is sent some time after that changes.\nTo send it now, run: gittorrent patch send {patch}",
        describe_time(due)
    )
}

/// Not in the local timezone, so that sharing the output doesn't give it away.
pub fn describe_time(time: SystemTime) -> String {
    let time = humantime::format_rfc3339_seconds(time).to_string();
    time.replace('T', " ").replace('Z', " UTC")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch() -> PatchId {
        PatchId::parse(&"ab".repeat(32)).unwrap()
    }

    #[test]
    fn a_due_time_is_shown_with_the_wait_and_how_to_skip_it() {
        let text =
            |seconds| describe_due(patch(), SystemTime::now() + Duration::from_secs(seconds));
        for (seconds, expected) in [
            (0, "within a minute"),
            (55, "within a minute"),
            (5 * 60, "in about 5 minutes"),
            (60 * 60, "in about 60 minutes"),
        ] {
            let text = text(seconds);
            let start = format!("It will be sent to others {expected}, at 20");
            assert!(text.starts_with(&start), "{text}");
            assert!(
                text.contains(" UTC. Until then, nobody else can see it"),
                "{text}"
            );
            let end = format!("To send it now, run: gittorrent patch send {}", patch());
            assert_eq!(text.lines().last(), Some(end.as_str()));
        }
        // Such as when the clock changed in the meantime.
        let past = describe_due(patch(), SystemTime::UNIX_EPOCH);
        let expected = "It will be sent to others within a minute, at 1970-01-01 00:00:00 UTC.";
        assert!(past.starts_with(expected), "{past}");
    }

    #[test]
    fn each_outcome_says_who_has_it_and_what_happens_next() {
        let elsewhere = describe_spread("patch", Spread::Elsewhere);
        assert!(elsewhere.starts_with("Another computer has this patch too now"));
        let elsewhere = describe_spread("update", Spread::Elsewhere);
        assert!(elsewhere.starts_with("Another computer has this update too now"));
        // A patch always waits, but an update only if someone could have taken it.
        for (what, spread, is_waiting) in [
            ("patch", Spread::NobodyThere, true),
            ("patch", Spread::NotTaken, true),
            ("update", Spread::NobodyThere, false),
            ("update", Spread::NotTaken, true),
        ] {
            let text = describe_spread(what, spread);
            let tries_again = text.contains("ries again within 20 minutes");
            assert_eq!(tries_again, is_waiting, "{text}");
            let is_there = text.contains("thers who share the repo can be reached")
                || text.contains("thers who share this repo can be reached");
            assert_eq!(is_there, spread == Spread::NotTaken, "{text}");
        }
    }

    #[cfg(feature = "test-transport")]
    mod between_nodes {
        use std::io::Write;

        use gittorrent_net::loopback::Loopback;

        use super::*;
        use crate::sync::tests::between_nodes::{Nodes, serve, sign_patch, syncer};

        type Node = Arc<Syncer<Loopback>>;

        const MINUTE: Duration = Duration::from_secs(60);

        fn nodes() -> (Nodes, Node, Node) {
            let nodes = Nodes::new();
            let node = |name| Arc::new(syncer(nodes.dir.path(), name));
            let (alice, bob) = (node("alice"), node("bob"));
            (nodes, alice, bob)
        }

        /// Submits a patch at Alice's node that is due then. Also returns what would give it
        /// to another node in the same form.
        fn submit(nodes: &Nodes, node: &Node, due: SystemTime) -> (PatchId, Vec<u8>) {
            let (signed, mut pack) = new_patch(nodes);
            let repo = nodes.state.repo;
            let id = node.store.add_unsent_patch(repo, &signed, &mut pack, due);
            (id.unwrap(), signed)
        }

        fn new_patch(nodes: &Nodes) -> (Vec<u8>, (Manifest, std::fs::File)) {
            let manifest = Manifest::of(&b"patch"[..]).unwrap();
            let (_, signed) = sign_patch(nodes.state.repo, &[], manifest.id());
            let mut pack = tempfile::tempfile().unwrap();
            pack.write_all(b"patch").unwrap();
            (signed, (manifest, pack))
        }

        fn add(nodes: &Nodes, node: &Node, signed: &[u8]) {
            let (_, mut pack) = new_patch(nodes);
            node.store
                .add_patch(nodes.state.repo, signed, &mut pack)
                .unwrap();
        }

        /// How long the only patch still waits. It must be as long as for a late one.
        #[track_caller]
        fn assert_postponed(nodes: &Nodes, node: &Node, id: PatchId) {
            let unsent = node.store.unsent_patches(nodes.state.repo).unwrap();
            let [(unsent, due)] = unsent[..] else {
                panic!("{unsent:?}")
            };
            assert_eq!(unsent, id);
            let wait = due.duration_since(SystemTime::now()).unwrap();
            assert!((4 * MINUTE..=20 * MINUTE).contains(&wait), "{wait:?}");
            assert_eq!(node.store.patches(nodes.state.repo).unwrap(), []);
        }

        #[tokio::test]
        async fn a_patch_waits_until_someone_else_has_it() {
            let (nodes, alice, bob) = nodes();
            let repo = nodes.state.repo;
            let (id, signed) = submit(&nodes, &alice, SystemTime::now());
            // Nobody is known.
            assert_eq!(alice.send_patch(repo, id).await, Ok(Spread::NobodyThere));
            assert_postponed(&nodes, &alice, id);
            let problem = alice.monitor.activity().problems.pop().unwrap();
            let expected = format!(
                "couldn't send the patch {id} yet, because nobody who shares the repo could be reached"
            );
            assert_eq!(problem.reason, expected);

            // Bob can't take anything now.
            let address = serve(&bob, repo);
            alice.contacts.answered(repo, address);
            let busy = bob
                .taking
                .acquire_many(bob.taking.available_permits() as u32);
            let busy = busy.await.unwrap();
            assert_eq!(alice.send_patch(repo, id).await, Ok(Spread::NotTaken));
            assert_postponed(&nodes, &alice, id);
            drop(busy);

            // As soon as he offers it, she does too.
            add(&nodes, &bob, &signed);
            assert_eq!(alice.send_patch(repo, id).await, Ok(Spread::Elsewhere));
            assert_eq!(alice.store.patches(repo).unwrap(), [id]);
            assert_eq!(alice.store.unsent_patches(repo).unwrap(), []);
            let circuits = alice.monitor.activity().circuits;
            assert!(!circuits.is_empty());
            let purpose = Purpose::SendPatch(id);
            assert!(circuits.iter().all(|circuit| circuit.purpose == purpose));
            // Asking for it again sends nothing.
            assert_eq!(alice.send_patch(repo, id).await, Ok(Spread::Elsewhere));
            assert_eq!(alice.monitor.activity().circuits.len(), circuits.len());
        }

        #[tokio::test]
        async fn an_update_is_held_back_only_from_those_who_dont_take_it() {
            let (mut nodes, alice, bob) = nodes();
            let repo = nodes.state.repo;
            let url = RepoUrl {
                repo,
                peers: Vec::new(),
            };
            let is_held_back = || alice.store.held_back(repo).unwrap().is_some();
            nodes.push(b"second");
            assert!(is_held_back());
            let address = serve(&bob, repo);
            alice.contacts.answered(repo, address);
            let busy = bob
                .taking
                .acquire_many(bob.taking.available_permits() as u32);
            let busy = busy.await.unwrap();
            assert_eq!(alice.spread_update(&url).await, Ok(Spread::NotTaken));
            assert!(is_held_back());
            drop(busy);
            assert_eq!(alice.spread_update(&url).await, Ok(Spread::Elsewhere));
            assert!(!is_held_back());
            assert_eq!(nodes.bobs_number(), 2);

            // Nobody could get it elsewhere.
            alice.contacts.remove(repo, address);
            nodes.push(b"third");
            assert!(is_held_back());
            assert_eq!(alice.spread_update(&url).await, Ok(Spread::NobodyThere));
            assert!(!is_held_back());
        }

        #[tokio::test]
        async fn a_patch_is_sent_when_it_is_due_but_not_right_after_a_pause() {
            let (nodes, alice, _) = nodes();
            let repo = nodes.state.repo;
            let now = SystemTime::now();
            let (id, signed) = submit(&nodes, &alice, now + 30 * MINUTE);
            let next = async |longest_delay| alice.send_next(repo, longest_delay).await.unwrap();
            let sent = || alice.monitor.activity().problems.len();
            // It isn't due yet.
            let wait = next(CHECK).await;
            assert!((29 * MINUTE..=30 * MINUTE).contains(&wait), "{wait:?}");
            assert_eq!(sent(), 0);

            // After a restart, and after the computer slept or its clock was set back, it gets
            // another random time.
            for (due, longest_delay) in [
                (now - Duration::from_secs(1), Duration::ZERO),
                (now - 2 * MINUTE, CHECK),
                (now + 90 * MINUTE, CHECK),
            ] {
                alice.store.set_due(repo, id, due).unwrap();
                assert_eq!(next(longest_delay).await, Duration::ZERO);
                assert_postponed(&nodes, &alice, id);
                assert_eq!(sent(), 0);
            }

            // This is as punctual as the daemon is. It fails, because nobody is known.
            alice.store.set_due(repo, id, now).unwrap();
            assert_eq!(next(CHECK).await, Duration::ZERO);
            assert_eq!(sent(), 1);
            assert_postponed(&nodes, &alice, id);

            // Nothing is left to wait for.
            add(&nodes, &alice, &signed);
            assert_eq!(next(CHECK).await, Duration::MAX);
        }

        #[tokio::test]
        async fn whoever_is_offered_something_gets_nothing_else() {
            let (mut nodes, alice, _) = nodes();
            let repo = nodes.state.repo;
            let official = nodes.state.packs[0];
            nodes.push(b"second");
            let (id, signed) = submit(&nodes, &alice, SystemTime::now());
            let pack = Manifest::of(&b"patch"[..]).unwrap().id();
            let (other, _) = sign_patch(repo, &[], pack);
            let wrapped = |patch| Wrapped {
                store: alice.store.clone(),
                repo,
                patch,
            };
            let has = |source: &Wrapped, pack| {
                let found = source.manifest(pack).unwrap().is_some();
                assert_eq!(source.chunk(pack, 0).unwrap().is_some(), found);
                found
            };
            let update = wrapped(None);
            assert_eq!(update.records().unwrap().verify(repo).unwrap().number, 2);
            assert!(has(&update, nodes.state.packs[1]) && !has(&update, pack));
            assert_eq!(update.patch(id).unwrap(), None);

            let patch = wrapped(Some(id));
            // The first time it is unsent, and then someone else has it.
            for _ in 0..2 {
                let error = patch.records().unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
                assert_eq!(patch.patch(id).unwrap().as_ref(), Some(&signed));
                assert_eq!(patch.patch(other).unwrap(), None);
                assert!(has(&patch, pack) && !has(&patch, official));
                assert_eq!(patch.chunk(pack, 1).unwrap(), None);
                alice.store.set_sent(repo, id).unwrap();
            }
            // Nor does this node say what else it has, or whom it knows.
            for source in [update, patch] {
                assert_eq!(source.patches().unwrap(), []);
                assert_eq!(source.peers(), Vec::<String>::new());
            }
        }

        #[tokio::test]
        async fn the_daemon_sends_what_waited_and_what_is_new() {
            let (mut nodes, mut alice, bob) = nodes();
            let repo = nodes.state.repo;
            let times = &mut Arc::get_mut(&mut alice).unwrap().times;
            times.patch_min = Duration::from_millis(50);
            times.late_max = Duration::from_millis(100);
            let address = serve(&bob, repo);
            alice.contacts.answered(repo, address);
            let now = SystemTime::now();
            let (first, signed) = submit(&nodes, &alice, now - 30 * MINUTE);
            add(&nodes, &bob, &signed);
            nodes.push(b"second");
            let daemon = tokio::spawn({
                let alice = alice.clone();
                async move { alice.send_all(repo).await }
            });
            let wait_until = async |is_sent: &dyn Fn() -> bool| {
                let start = tokio::time::Instant::now();
                while !is_sent() {
                    assert!(start.elapsed() < Duration::from_secs(20));
                    sleep(Duration::from_millis(5)).await;
                }
            };
            wait_until(&|| alice.store.patches(repo).unwrap() == [first]).await;
            wait_until(&|| nodes.bobs_number() == 2).await;
            wait_until(&|| alice.store.held_back(repo).unwrap().is_none()).await;

            // The daemon sleeps for a minute now, unless it is told.
            let (second, signed) = submit(&nodes, &alice, SystemTime::now());
            add(&nodes, &bob, &signed);
            alice.wait_to_send(&RepoUrl {
                repo,
                peers: vec![address],
            });
            wait_until(&|| alice.store.patches(repo).unwrap().contains(&second)).await;
            daemon.abort();
        }
    }
}
