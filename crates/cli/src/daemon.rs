//! The background process that owns the connection to Tor and serves repos to
//! other nodes. Commands start it when they need it, and it keeps running.

use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use futures::StreamExt;
use gittorrent_core::chunks::PackId;
use gittorrent_core::files::{create_private_dir, describe};
use gittorrent_core::identity::Identity;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Records, RepoId};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::monitor::{Monitor, Monitored, Purpose};
use gittorrent_net::pex::Contacts;
use gittorrent_net::protocol::{self, Offered};
use gittorrent_net::swarm::{self, Piece, Progress, Summary, Waits};
use gittorrent_net::tor::Tor;
use gittorrent_net::transport::{Host, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::sleep;
use zeroize::Zeroizing;

use crate::local::{self, Answer, Downloading, Files, Request, Status};
use crate::sync::{Doubt, MAX_CHECKS, MAX_TAKEN, Served, Syncer, Times};
use crate::unlocked::Key;

/// How many connections from peers each repo has at once. Others wait.
const MAX_CONNECTIONS: usize = 100;

/// How many pieces of a download can wait for git to take them.
const MAX_WAITING_PIECES: usize = 4;

/// Tests shorten the time that the key stays unlocked.
const MINUTE: Duration = Duration::from_secs(60);

/// Runs the daemon until it is told to stop, which ends the process. If one is
/// already running for this data folder, it says so and returns.
pub fn run(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let files = Files::new(data_dir);
    create_private_dir(&files.dir).map_err(|e| describe(e, "can't create", &files.dir))?;
    let Some(_lock) = lock(&files.pid).map_err(|e| describe(e, "can't lock", &files.pid))? else {
        println!("The daemon is already running.");
        return Ok(());
    };
    tokio::runtime::Runtime::new()?.block_on(async {
        let mut stop = signal(SignalKind::terminate())?;
        tokio::select! {
            result = connect_and_serve(data_dir, &files) => result,
            _ = stop.recv() => {
                // A command that still waits for an answer finds this in the log.
                eprintln!("{}", local::STOPPED);
                // Everything on the disk can cope with a crash, so nothing has to be
                // finished first. Returning would wait for work in the background.
                process::exit(0)
            }
        }
    })
}

async fn connect_and_serve(data_dir: &Path, files: &Files) -> Result<(), Box<dyn Error>> {
    #[cfg(feature = "test-transport")]
    if let Some((network, waits)) = crate::test_network::from_env(data_dir) {
        let minute = crate::test_network::minute().unwrap_or(MINUTE);
        let times = Times::current();
        return Ok(serve(data_dir, files, network, waits, times, minute).await?);
    }
    let tor = Tor::new(&data_dir.join("tor")).await?;
    let (waits, times) = (Waits::default(), Times::current());
    Ok(serve(data_dir, files, tor, waits, times, MINUTE).await?)
}

/// Writes this process's ID to the file and locks it, or returns `None` if
/// another daemon has it locked. The lock ends with the process.
fn lock(path: &Path) -> io::Result<Option<File>> {
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
        // To find out whether a daemon runs, `gittorrent daemon stop` shares the lock for a
        // moment. Only a daemon keeps others from sharing it.
        match file.try_lock_shared() {
            Ok(()) => file.unlock()?,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        thread::sleep(Duration::from_millis(1));
    }
    file.set_len(0)?;
    writeln!(file, "{}", std::process::id())?;
    Ok(Some(file))
}

async fn serve(
    data_dir: &Path,
    files: &Files,
    transport: impl Transport,
    waits: Waits,
    times: Times,
    minute: Duration,
) -> io::Result<()> {
    // Left over from a daemon that is gone, since this one has the lock.
    match fs::remove_file(&files.socket) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(describe(e, "can't delete", &files.socket));
        }
        _ => {}
    }
    let listener = UnixListener::bind(&files.socket)
        .map_err(|e| describe(e, "can't open the socket", &files.socket))?;
    // Its folder keeps others out too, already before this.
    fs::set_permissions(&files.socket, fs::Permissions::from_mode(0o600))
        .map_err(|e| describe(e, "can't protect", &files.socket))?;

    let daemon = Arc::new(Daemon::new(data_dir, transport, waits, times, minute));
    let key = daemon.key.clone();
    tokio::spawn(async move {
        loop {
            sleep(minute).await;
            key.wipe_if_locked();
        }
    });
    // A crash or an error got in the way of these.
    for repo in daemon.store.unfinished_removals()? {
        if let Err(error) = daemon.finish_removal(repo).await {
            eprintln!("can't delete what is left of the repo {repo}: {error}");
        }
    }
    for repo in daemon.store.repos()? {
        if let Err(error) = daemon.host(repo, times.after_start(), false) {
            eprintln!("can't serve the repo {repo}: {error}");
            let reason = format!("this node can't serve the repo: {error}");
            daemon.monitor.report(repo, None, &reason);
        }
    }
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    // It fails only if the command was stopped.
                    let _ = daemon.answer(stream).await;
                });
            }
            Err(error) => {
                eprintln!("can't accept a connection from a command: {error}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

struct Daemon<T> {
    store: Arc<Store>,
    transport: Arc<T>,
    waits: Waits,
    hosted: Mutex<HashMap<RepoId, Hosted>>,
    /// Whoever has this can start or stop serving repos.
    hosting: tokio::sync::Mutex<()>,
    monitor: Arc<Monitor>,
    key: Arc<Key>,
    syncer: Arc<Syncer<T>>,
}

/// A repo that other nodes can get from this one.
struct Hosted {
    address: OnionAddress,
    reachable: watch::Receiver<bool>,
    /// Those that serve it, keep it up to date, and send what is published here.
    tasks: [JoinHandle<()>; 3],
}

impl<T: Transport> Daemon<T> {
    fn new(data_dir: &Path, transport: T, waits: Waits, times: Times, minute: Duration) -> Self {
        let store = Arc::new(Store::new(data_dir));
        let transport = Arc::new(transport);
        let monitor = Arc::<Monitor>::default();
        let syncer = Arc::new(Syncer {
            store: store.clone(),
            data_dir: data_dir.to_owned(),
            transport: transport.clone(),
            monitor: monitor.clone(),
            waits,
            times,
            syncs: Mutex::default(),
            contacts: Arc::new(Contacts::new(store.clone())),
            checks: Semaphore::new(MAX_CHECKS),
            taking: Semaphore::new(MAX_TAKEN),
            sending: Mutex::default(),
        });
        Self {
            store,
            transport,
            waits,
            hosted: Mutex::default(),
            hosting: tokio::sync::Mutex::default(),
            monitor,
            key: Arc::new(Key::new(data_dir, minute)),
            syncer,
        }
    }

    /// The only way to make connections, so that `gittorrent status` shows them.
    fn transport(&self, repo: RepoId, purpose: Purpose) -> Monitored<T> {
        Monitored {
            transport: self.transport.clone(),
            monitor: self.monitor.clone(),
            repo,
            purpose,
        }
    }

    async fn answer(&self, mut stream: UnixStream) -> io::Result<()> {
        // This can contain a passphrase. It is large enough for one, because a
        // buffer that grows leaves copies in memory.
        let mut request = Zeroizing::new(Vec::with_capacity(4096));
        stream.read_to_end(&mut request).await?;
        let answer = match postcard::from_bytes(&request) {
            Ok(Request::Download(repo, peers, packs)) => {
                let url = RepoUrl { repo, peers };
                let summary = self.download(&url, &packs, &mut stream).await?;
                summary.map(Answer::Downloaded)
            }
            Ok(request) => self.handle(request).await,
            Err(_) => Err("the daemon is from another version of GitTorrent".to_owned()),
        };
        stream.write_all(&local::encode(&answer)?).await
    }

    /// Passes each piece on to the command as soon as it arrives. The outer error
    /// means that the command was stopped, which ends the download too.
    async fn download(
        &self,
        url: &RepoUrl,
        packs: &[PackId],
        command: &mut UnixStream,
    ) -> io::Result<Result<Summary, String>> {
        let (sender, mut pieces) = mpsc::channel(MAX_WAITING_PIECES);
        let (progress, mut shown) = watch::channel(Progress::default());
        let show = |new| _ = progress.send_replace(new);
        let download = async move { Ok(self.get_packs(url, packs, &sender, show).await) };
        let pass_on = async {
            loop {
                let part = tokio::select! {
                    // Progress comes first, or the end of the pieces would hide the last.
                    biased;
                    Ok(()) = shown.changed() => {
                        Downloading::Progress(shown.borrow_and_update().clone())
                    }
                    piece = pieces.recv() => match piece {
                        Some(piece) => Downloading::Piece(piece),
                        None => break,
                    }
                };
                let part = local::encode(&Ok(Answer::Downloading(part)))?;
                command.write_all(&part).await?;
            }
            io::Result::Ok(())
        };
        let (result, ()) = tokio::try_join!(download, pass_on)?;
        Ok(result)
    }

    /// Does the same as `swarm::download`, but only for packs that this node doesn't
    /// have. It sends the others first, because they are all from earlier states, so
    /// they don't build on the new ones.
    async fn get_packs(
        &self,
        url: &RepoUrl,
        packs: &[PackId],
        pieces: &mpsc::Sender<Piece>,
        show: impl Fn(Progress) + Send + Sync,
    ) -> Result<Summary, String> {
        if self.is_published_here(url.repo)? {
            self.read_stored(url.repo, packs, pieces).await?;
            return Ok(Summary::default());
        }
        // A damaged one can be replaced.
        let has = |pack: &PackId| matches!(self.store.manifest(url.repo, *pack), Ok(Some(_)));
        let (stored, missing): (Vec<_>, Vec<_>) = packs.iter().partition(|&pack| has(pack));
        self.read_stored(url.repo, &stored, pieces).await?;
        if missing.is_empty() {
            return Ok(Summary::default());
        }
        let transport = self.transport(url.repo, Purpose::Download);
        let url = self.syncer.with_contacts(&without_self(&self.store, url));
        swarm::download(&transport, &url, &missing, self.waits, pieces, show).await
    }

    /// Whether this node has a repo that it didn't get from others, or to which its
    /// user has pushed since.
    fn is_published_here(&self, repo: RepoId) -> Result<bool, String> {
        let peers = self.store.peers(repo).map_err(|e| e.to_string())?;
        Ok(peers.is_empty() && self.store.state(repo).map_err(|e| e.to_string())?.is_some())
    }

    /// Gets the newest records of a repo from this node or the peers in the URL.
    async fn records(&self, url: &RepoUrl) -> Result<Answer, String> {
        let error = |e: io::Error| e.to_string();
        let url = without_self(&self.store, url);
        // What this node publishes is official here at once. Until nodes sync, it
        // doesn't learn what the same user publishes on another.
        let is_from_others = !self.store.peers(url.repo).map_err(error)?.is_empty();
        let can_ask = is_from_others && !url.peers.is_empty();
        let stored = match self.store.records(url.repo) {
            // Others can make up for this, and `gittorrent status` shows it.
            Err(_) if can_ask => None,
            Ok(Some(stored)) if !can_ask => return Ok(Answer::Records(stored)),
            stored => stored.map_err(error)?,
        };
        // The URL has to name someone, or this wouldn't be what the user asked for.
        let newest = if url.peers.is_empty() {
            let transport = self.transport(url.repo, Purpose::GetState);
            let newest = swarm::fetch_records(&transport, &url, self.waits).await;
            let newest = newest.map(|newest| (newest.records, newest.state));
            newest.map_err(Doubt::Unknown)
        } else {
            self.syncer.fetch_records(&url).await
        };
        let (records, state) = match (newest, stored.as_ref()) {
            (Ok(newest), _) => newest,
            (Err(doubt), Some(stored)) => {
                return Ok(Answer::OnlyStored(stored.clone(), doubt));
            }
            (Err(doubt), None) => return Err(doubt.reason()),
        };
        // Usually, both are the same.
        let is_ahead = |stored: &Records| {
            let stored = stored.verify(url.repo);
            stored.is_ok_and(|stored| stored.number >= state.number)
        };
        let newest = stored.filter(is_ahead).unwrap_or(records);
        Ok(Answer::Records(newest))
    }

    /// Sends packs that this node has.
    async fn read_stored(
        &self,
        repo: RepoId,
        packs: &[PackId],
        pieces: &mpsc::Sender<Piece>,
    ) -> Result<(), String> {
        let stopped = |_| "the command was stopped".to_owned();
        for &pack in packs {
            let manifest = self.store.manifest(repo, pack).map_err(|e| e.to_string())?;
            let manifest = manifest.ok_or_else(|| self.store.damaged(repo).to_string())?;
            for index in 0..manifest.len() {
                let chunk = self.store.chunk(repo, pack, index);
                let chunk = chunk.map_err(|e| e.to_string())?.unwrap_or_default();
                if !manifest.matches(index, &chunk) {
                    return Err(self.store.damaged(repo).to_string());
                }
                let sent = pieces.send(Piece::Chunk(chunk)).await;
                sent.map_err(stopped)?;
            }
            pieces.send(Piece::EndOfPack).await.map_err(stopped)?;
        }
        Ok(())
    }

    async fn handle(&self, request: Request) -> Result<Answer, String> {
        match request {
            Request::Host(repo) => {
                let _hosting = self.hosting.lock().await;
                // Its state is new, unless it is already being served.
                let first_sync = self.syncer.times.after_sync();
                let introduces = self.syncer.times.announces_new;
                let address = self.host(repo, first_sync, introduces);
                Ok(Answer::Address(address.map_err(|e| e.to_string())?))
            }
            Request::Spread(repo, peers) => {
                let url = RepoUrl { repo, peers };
                // If nobody takes it now, this node has to know whom to ask later.
                self.syncer.contacts.learn(repo, &url.peers);
                let spread = self.syncer.spread_update(&url).await;
                spread.map(Answer::Spread)
            }
            Request::WaitToSend(repo, peers) => {
                self.syncer.wait_to_send(&RepoUrl { repo, peers });
                Ok(Answer::Done)
            }
            Request::SendPatch(repo, patch) => {
                let spread = self.syncer.send_patch(repo, patch).await;
                spread.map(Answer::Spread)
            }
            Request::GetPatches(repo, peers) => {
                self.get_patches(RepoUrl { repo, peers }).await;
                Ok(Answer::Done)
            }
            Request::WaitUntilReachable(repo) => {
                self.wait_until_reachable(repo).await?;
                Ok(Answer::Done)
            }
            Request::FindCopies(repo) => {
                let peers = self.syncer.find_copies(repo).await?;
                Ok(Answer::Peers(peers))
            }
            Request::Remove(repo) => {
                self.remove(repo).await.map_err(|e| e.to_string())?;
                Ok(Answer::Done)
            }
            Request::Download(..) => unreachable!("`answer` handles it"),
            Request::Records(repo, peers) => self.records(&RepoUrl { repo, peers }).await,
            Request::Unlock(passphrase) => {
                let key = self.key.clone();
                // It is slow on purpose, and other nodes shouldn't have to wait.
                let unlock = move || key.unlock(&passphrase).map_err(|e| e.to_string());
                let unlocked = tokio::task::spawn_blocking(unlock).await;
                unlocked.map_err(|e| e.to_string())??;
                Ok(Answer::Done)
            }
            Request::CheckKey => self.with_key(|_| Answer::Done),
            Request::SignNewRepo(genesis, state) => {
                self.with_key(|key| Answer::Records(Records::new(&genesis, &state, key)))
            }
            Request::Sign(state) => self.with_key(|key| Answer::Signed(state.sign(key))),
            Request::SignPatch(patch) => self.with_key(|key| Answer::Signed(patch.sign(key))),
            Request::Status => {
                let network = self.transport.network().await;
                let syncs = self.syncer.syncs.lock().unwrap().clone();
                let hosted = self.hosted.lock().unwrap();
                let served = hosted.iter().map(|(&repo, hosted)| (repo, hosted.address));
                let known = hosted
                    .keys()
                    .map(|&repo| (repo, self.syncer.contacts.all(repo)));
                Ok(Answer::Status(Status {
                    network,
                    served: served.collect(),
                    activity: self.monitor.activity(),
                    syncs: syncs.into_iter().collect(),
                    known: known.collect(),
                }))
            }
        }
    }

    /// Gets new patches, but doesn't wait long for peers that are slow or offline. That goes
    /// on in the background.
    async fn get_patches(&self, url: RepoUrl) {
        let answered = Arc::new(Notify::new());
        let (syncer, tell) = (self.syncer.clone(), answered.clone());
        let get = tokio::spawn(async move { syncer.get_patches(&url, &tell).await });
        let enough = async {
            answered.notified().await;
            sleep(self.waits.pause).await;
        };
        tokio::select! {
            _ = get => {}
            () = enough => {}
            () = sleep(self.waits.slow) => {}
        }
    }

    fn with_key(&self, answer: impl FnOnce(&Identity) -> Answer) -> Result<Answer, String> {
        let answer = self.key.with(answer).map_err(|e| e.to_string())?;
        Ok(answer.unwrap_or(Answer::Locked))
    }

    /// Serves a stored repo and keeps it up to date, unless that is already
    /// happening. The first sync takes place after the time `first_sync`. If it
    /// `introduces` itself, it tells others where it serves the repo before that.
    fn host(
        &self,
        repo: RepoId,
        first_sync: Duration,
        introduces: bool,
    ) -> io::Result<OnionAddress> {
        let mut hosted = self.hosted.lock().unwrap();
        if let Some(hosted) = hosted.get(&repo) {
            // The repo may have been deleted and cloned again since.
            self.store.set_address(repo, hosted.address)?;
            self.syncer.contacts.save(repo);
            return Ok(hosted.address);
        }
        if self.store.state(repo)?.is_none() {
            return Err(io::Error::other("this node doesn't have that repo"));
        }
        let host = self.transport(repo, Purpose::Serve).host(repo)?;
        let (address, reachable) = (host.address, host.reachable.clone());
        self.store.set_address(repo, address)?;
        // Some peers could already be known from when the repo was downloaded.
        self.syncer.contacts.save(repo);
        let (syncer, monitor) = (self.syncer.clone(), self.monitor.clone());
        let serve = tokio::spawn(async move {
            serve_peers(syncer, repo, host).await;
            let reason = "stopped serving the repo, because its address was closed";
            eprintln!("{reason}: {repo}");
            monitor.report(repo, None, reason);
        });
        let (syncer, others_can_reach) = (self.syncer.clone(), reachable.clone());
        let sync = tokio::spawn(async move {
            let introduce = async {
                if introduces {
                    syncer.introduce(repo, address, others_can_reach).await;
                }
            };
            tokio::join!(introduce, syncer.run(repo, first_sync));
        });
        let syncer = self.syncer.clone();
        let send = tokio::spawn(async move { syncer.send_all(repo).await });
        let new = Hosted {
            address,
            reachable,
            tasks: [serve, sync, send],
        };
        hosted.insert(repo, new);
        Ok(address)
    }

    async fn wait_until_reachable(&self, repo: RepoId) -> Result<(), String> {
        let hosted = self
            .hosted
            .lock()
            .unwrap()
            .get(&repo)
            .map(|hosted| (hosted.address, hosted.reachable.clone()));
        let (address, reachable) = hosted.ok_or("this node doesn't serve that repo")?;
        let transport = self.transport(repo, Purpose::CheckAddress);
        swarm::wait_until_reachable(&transport, address, reachable, self.waits).await
    }

    /// Stops serving a repo, and deletes everything that this node has of it.
    async fn remove(&self, repo: RepoId) -> io::Result<()> {
        let _hosting = self.hosting.lock().await;
        // From here on, not even a restart brings it back.
        self.store.start_removal(repo)?;
        let hosted = self.hosted.lock().unwrap().remove(&repo);
        if let Some(hosted) = hosted {
            for task in hosted.tasks {
                task.abort();
                // The address is open until the task has really ended.
                let _ = task.await;
            }
        }
        self.syncer.syncs.lock().unwrap().remove(&repo);
        self.syncer.sending.lock().unwrap().remove(&repo);
        self.syncer.contacts.forget(repo);
        self.monitor.forget(repo);
        self.finish_removal(repo).await.map_err(|error| {
            io::Error::other(format!(
                "this node stopped seeding the repo, but couldn't delete everything yet: {error}. It tries again the next time that its daemon starts"
            ))
        })
    }

    /// Deletes what is left of a repo whose removal was started.
    async fn finish_removal(&self, repo: RepoId) -> io::Result<()> {
        // If the user got it again since, the address is in use.
        if !self.store.repos()?.contains(&repo) {
            self.transport.forget(repo).await?;
        }
        self.store.finish_removal(repo)
    }
}

/// Leaves out this node's own address, which has nothing that isn't stored here.
pub(crate) fn without_self(store: &Store, url: &RepoUrl) -> RepoUrl {
    let mut url = url.clone();
    if let Ok(Some(own)) = store.address(url.repo) {
        url.peers.retain(|&peer| peer != own);
    }
    url
}

/// Answers the nodes that connect to a repo's address.
async fn serve_peers<S>(syncer: Arc<Syncer<impl Transport>>, repo: RepoId, mut host: Host<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let source = Arc::new(Served { syncer, repo });
    let mut peers = JoinSet::new();
    loop {
        tokio::select! {
            stream = host.connections.next(), if peers.len() < MAX_CONNECTIONS => {
                let Some(mut stream) = stream else { break };
                let source = source.clone();
                peers.spawn(async move {
                    // If this fails, it is up to the peer to try again.
                    let served = protocol::serve(&mut stream, repo, &*source).await;
                    let syncer = &source.syncer;
                    match served {
                        Ok(Some(Offered::State(number))) => {
                            syncer.take(&mut stream, repo, number).await;
                        }
                        Ok(Some(Offered::Patch(patch))) => {
                            syncer.take_patch(&mut stream, repo, patch).await;
                        }
                        Ok(None) | Err(_) => {}
                    }
                });
            }
            Some(_) = peers.join_next() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn only_one_daemon_can_have_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        fs::write(&path, "a much longer line from an old daemon\n").unwrap();

        let first = lock(&path).unwrap().unwrap();
        let pid = format!("{}\n", std::process::id());
        assert_eq!(fs::read_to_string(&path).unwrap(), pid);
        assert!(lock(&path).unwrap().is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), pid);

        drop(first);
        // Other tests start git at the same time. Until a new process runs its program, it
        // has a copy of every open file, which keeps this one locked for a moment.
        let start = Instant::now();
        while lock(&path).unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_check_for_a_daemon_doesnt_keep_one_from_starting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let check = File::create(&path).unwrap();
        check.lock_shared().unwrap();
        thread::scope(|scope| {
            let daemon = scope.spawn(|| lock(&path).unwrap());
            thread::sleep(Duration::from_millis(50));
            assert!(!daemon.is_finished());
            drop(check);
            assert!(daemon.join().unwrap().is_some());
        });
    }

    #[cfg(feature = "test-transport")]
    mod reachability {
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicBool, Ordering};

        use gittorrent_core::chunks::Manifest;
        use gittorrent_core::identity::Nickname;
        use gittorrent_core::records::{Genesis, State};
        use gittorrent_net::loopback::Loopback;
        use gittorrent_net::transport::Network;

        use super::*;

        /// Never says that an address is reachable, like Arti while a relay
        /// doesn't answer.
        struct Silent {
            network: Loopback,
            /// Whether deleting an address fails.
            keeps: AtomicBool,
        }

        impl Transport for Silent {
            type Stream = UnixStream;

            async fn connect(&self, peer: OnionAddress) -> io::Result<UnixStream> {
                self.network.connect(peer).await
            }

            fn host(&self, repo: RepoId) -> io::Result<Host<UnixStream>> {
                let mut host = self.network.host(repo)?;
                host.reachable = watch::channel(false).1;
                Ok(host)
            }

            async fn forget(&self, repo: RepoId) -> io::Result<()> {
                if self.keeps.load(Ordering::Relaxed) {
                    return Err(io::Error::other("it is stuck"));
                }
                self.network.forget(repo).await
            }

            fn problem(&self) -> Option<String> {
                None
            }

            async fn network(&self) -> Network {
                self.network.network().await
            }

            fn circuit(&self, stream: &UnixStream) -> Option<String> {
                self.network.circuit(stream)
            }
        }

        /// Has one repo.
        fn daemon(dir: &Path) -> (Daemon<Silent>, RepoId) {
            let network = dir.join("network");
            fs::create_dir(&network).unwrap();
            let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
            let genesis = Genesis::generate(alice.public_key()).unwrap();
            let repo = genesis.id();
            let manifest = Manifest::of(io::empty()).unwrap();
            let state = State {
                repo,
                number: 1,
                default_branch: "refs/heads/main".to_owned(),
                refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
                packs: vec![manifest.id()],
            };
            let data_dir = dir.join("data");
            let records = Records::new(&genesis, &state, &alice);
            let mut packs = [(manifest, tempfile::tempfile().unwrap())];
            let store = Store::new(&data_dir);
            store.add(repo, &records, &mut packs, &[]).unwrap();
            let transport = Silent {
                network: Loopback {
                    network,
                    node: "alice".into(),
                },
                keeps: AtomicBool::new(false),
            };
            let waits = Waits {
                slow: Duration::from_millis(10),
                give_up: Duration::from_millis(500),
                ..Waits::default()
            };
            let daemon = Daemon::new(&data_dir, transport, waits, Times::NORMAL, MINUTE);
            (daemon, repo)
        }

        #[tokio::test]
        async fn an_address_that_works_is_reachable_even_if_nothing_says_so() {
            let dir = tempfile::tempdir().unwrap();
            let (daemon, repo) = daemon(dir.path());

            assert!(daemon.wait_until_reachable(repo).await.is_err());
            daemon.host(repo, MINUTE, false).unwrap();
            assert_eq!(daemon.wait_until_reachable(repo).await, Ok(()));

            fs::remove_dir_all(dir.path().join("network")).unwrap();
            let error = daemon.wait_until_reachable(repo).await.unwrap_err();
            assert!(error.contains("unusually long"), "{error}");
            let problems = daemon.monitor.activity().problems;
            assert_eq!(problems.len(), 1);
            assert_eq!(problems[0].reason, error);
        }

        #[tokio::test]
        async fn a_repo_is_gone_even_if_its_address_cant_be_deleted_yet() {
            let dir = tempfile::tempdir().unwrap();
            let (daemon, repo) = daemon(dir.path());
            let address = daemon.host(repo, MINUTE, false).unwrap();
            daemon.monitor.report(repo, None, "bad");
            daemon.transport.connect(address).await.unwrap();
            daemon.transport.keeps.store(true, Ordering::Relaxed);
            let error = daemon.remove(repo).await.unwrap_err().to_string();
            assert!(
                error.contains("yet: it is stuck. It tries again"),
                "{error}"
            );
            // Another test may be starting a program, which has a copy of every open socket
            // for a moment.
            let start = Instant::now();
            while daemon.transport.connect(address).await.is_ok() {
                assert!(start.elapsed() < Duration::from_secs(10));
                sleep(Duration::from_millis(1)).await;
            }
            assert!(daemon.hosted.lock().unwrap().is_empty());
            assert_eq!(daemon.monitor.activity(), Default::default());
            assert_eq!(daemon.store.repos().unwrap(), []);
            assert!(daemon.host(repo, MINUTE, false).is_err());

            // As at the next start.
            daemon.transport.keeps.store(false, Ordering::Relaxed);
            assert_eq!(daemon.store.unfinished_removals().unwrap(), [repo]);
            daemon.finish_removal(repo).await.unwrap();
            assert_eq!(daemon.store.unfinished_removals().unwrap(), []);
            assert!(daemon.remove(repo).await.is_err());
        }
    }
}
