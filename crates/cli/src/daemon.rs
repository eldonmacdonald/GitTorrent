//! The background process that owns the connection to Tor and serves repos to
//! other nodes. Commands start it when they need it, and it keeps running.

use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::files::{create_private_dir, describe};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Records, RepoId};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::protocol::{self, Source};
use gittorrent_net::swarm::{self, Piece, Summary, Waits};
use gittorrent_net::tor::Tor;
use gittorrent_net::transport::{Host, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

use crate::local::{self, Answer, Files, Request};

/// How many connections from peers each repo has at once. Others wait.
const MAX_CONNECTIONS: usize = 100;

/// How many pieces of a download can wait for git to take them.
const MAX_WAITING_PIECES: usize = 4;

/// Runs the daemon until something stops the process. If one is already running
/// for this data folder, it says so and returns.
pub fn run(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let files = Files::new(data_dir);
    create_private_dir(&files.dir).map_err(|e| describe(e, "can't create", &files.dir))?;
    let Some(_lock) = lock(&files.pid).map_err(|e| describe(e, "can't lock", &files.pid))? else {
        println!("The daemon is already running.");
        return Ok(());
    };
    tokio::runtime::Runtime::new()?.block_on(async {
        #[cfg(feature = "test-transport")]
        if let Some((network, waits)) = crate::test_network::from_env(data_dir) {
            return Ok(serve(data_dir, &files, network, waits).await?);
        }
        let tor = Tor::new(&data_dir.join("tor")).await?;
        Ok(serve(data_dir, &files, tor, Waits::default()).await?)
    })
}

/// Writes this process's ID to the file and locks it, or returns `None` if
/// another daemon has it locked. The lock ends with the process.
fn lock(path: &Path) -> io::Result<Option<File>> {
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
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

    let daemon = Arc::new(Daemon {
        store: Arc::new(Store::new(data_dir)),
        transport,
        waits,
        hosted: Mutex::default(),
    });
    for repo in daemon.store.repos()? {
        if let Err(error) = daemon.host(repo) {
            eprintln!("can't serve the repo {repo}: {error}");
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
    transport: T,
    waits: Waits,
    hosted: Mutex<HashMap<RepoId, Hosted>>,
}

/// A repo that other nodes can get from this one.
struct Hosted {
    address: OnionAddress,
    reachable: watch::Receiver<bool>,
    /// The task that serves it.
    task: JoinHandle<()>,
}

impl<T: Transport> Daemon<T> {
    async fn answer(&self, mut stream: UnixStream) -> io::Result<()> {
        let mut request = Vec::new();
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
        let download = async move {
            Ok(match self.store.state(url.repo) {
                Ok(Some(_)) => self.read_stored(url.repo, packs, &sender).await,
                Ok(None) => swarm::download(&self.transport, url, packs, self.waits, &sender).await,
                Err(error) => Err(error.to_string()),
            })
        };
        let pass_on = async {
            while let Some(piece) = pieces.recv().await {
                let piece = local::encode(&Ok(Answer::Piece(piece)))?;
                command.write_all(&piece).await?;
            }
            io::Result::Ok(())
        };
        let (result, ()) = tokio::try_join!(download, pass_on)?;
        Ok(result)
    }

    /// Does the same as `swarm::download` for a repo that this node has.
    async fn read_stored(
        &self,
        repo: RepoId,
        packs: &[PackId],
        pieces: &mpsc::Sender<Piece>,
    ) -> Result<Summary, String> {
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
        Ok(Summary::default())
    }

    async fn handle(&self, request: Request) -> Result<Answer, String> {
        match request {
            Request::Host(repo) => {
                let address = self.host(repo).map_err(|e| e.to_string())?;
                Ok(Answer::Address(address))
            }
            Request::WaitUntilReachable(repo) => {
                self.wait_until_reachable(repo).await?;
                Ok(Answer::Done)
            }
            Request::Remove(repo) => {
                self.remove(repo).await.map_err(|e| e.to_string())?;
                Ok(Answer::Done)
            }
            Request::Download(..) => unreachable!("`answer` handles it"),
            Request::State(repo, peers) => {
                // Only the node that shared a repo has it, so it is up to date.
                if let Some(state) = self.store.state(repo).map_err(|e| e.to_string())? {
                    return Ok(Answer::State(state));
                }
                let url = RepoUrl { repo, peers };
                let state = swarm::fetch_state(&self.transport, &url, self.waits).await?;
                Ok(Answer::State(state))
            }
        }
    }

    /// Serves a stored repo, unless that is already happening.
    fn host(&self, repo: RepoId) -> io::Result<OnionAddress> {
        let mut hosted = self.hosted.lock().unwrap();
        if let Some(hosted) = hosted.get(&repo) {
            return Ok(hosted.address);
        }
        if self.store.state(repo)?.is_none() {
            return Err(io::Error::other("this node doesn't have that repo"));
        }
        let host = self.transport.host(repo)?;
        let (address, reachable) = (host.address, host.reachable.clone());
        let task = tokio::spawn(serve_peers(self.store.clone(), repo, host));
        let new = Hosted {
            address,
            reachable,
            task,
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
        let (address, mut reachable) = hosted.ok_or("this node doesn't serve that repo")?;
        let reported = async {
            // An error means that nothing will change any more.
            if reachable.wait_for(|&reachable| reachable).await.is_err() {
                std::future::pending().await
            }
        };
        // Arti publishes an address to 16 relays, and says that it is reachable
        // only after all of them answered or 5 minutes passed. Others can often
        // connect long before that, so this tries the same.
        let checked = async {
            loop {
                sleep(self.waits.slow).await;
                if self.transport.connect(address).await.is_ok() {
                    break;
                }
            }
        };
        let wait = async {
            tokio::select! {
                () = reported => {}
                () = checked => {}
            }
        };
        timeout(self.waits.give_up, wait).await.map_err(|_| {
            self.transport
                .problem()
                .unwrap_or_else(|| "Tor is taking unusually long to set up its address".to_owned())
        })
    }

    async fn remove(&self, repo: RepoId) -> io::Result<()> {
        let hosted = self.hosted.lock().unwrap().remove(&repo);
        if let Some(hosted) = hosted {
            hosted.task.abort();
            // The address is open until the task has really ended.
            let _ = hosted.task.await;
        }
        self.store.remove(repo)
    }
}

/// A repo in the store.
struct Stored {
    store: Arc<Store>,
    repo: RepoId,
}

impl Source for Stored {
    fn records(&self) -> io::Result<Records> {
        let records = self.store.records(self.repo)?;
        records.ok_or_else(|| ErrorKind::NotFound.into())
    }

    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
        self.store.manifest(self.repo, pack)
    }

    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        self.store.chunk(self.repo, pack, index)
    }
}

/// Answers the nodes that connect to a repo's address.
async fn serve_peers<S>(store: Arc<Store>, repo: RepoId, mut host: Host<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let source = Arc::new(Stored { store, repo });
    let mut peers = JoinSet::new();
    loop {
        tokio::select! {
            stream = host.connections.next(), if peers.len() < MAX_CONNECTIONS => {
                let Some(mut stream) = stream else { break };
                let source = source.clone();
                peers.spawn(async move {
                    // It is up to the peer to try again.
                    let _ = protocol::serve(&mut stream, repo, &*source).await;
                });
            }
            Some(_) = peers.join_next() => {}
        }
    }
    eprintln!("stopped serving the repo {repo}, because its address was closed");
}

#[cfg(test)]
mod tests {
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
        assert!(lock(&path).unwrap().is_some());
    }

    #[cfg(feature = "test-transport")]
    mod reachability {
        use std::collections::BTreeMap;

        use gittorrent_core::identity::{Identity, Nickname};
        use gittorrent_core::records::{Genesis, State};
        use gittorrent_net::loopback::Loopback;

        use super::*;

        /// Never says that an address is reachable, like Arti while a relay
        /// doesn't answer.
        struct Silent(Loopback);

        impl Transport for Silent {
            type Stream = UnixStream;

            async fn connect(&self, peer: OnionAddress) -> io::Result<UnixStream> {
                self.0.connect(peer).await
            }

            fn host(&self, repo: RepoId) -> io::Result<Host<UnixStream>> {
                let mut host = self.0.host(repo)?;
                host.reachable = watch::channel(false).1;
                Ok(host)
            }

            fn problem(&self) -> Option<String> {
                None
            }
        }

        #[tokio::test]
        async fn an_address_that_works_is_reachable_even_if_nothing_says_so() {
            let dir = tempfile::tempdir().unwrap();
            let network = dir.path().join("network");
            fs::create_dir(&network).unwrap();
            let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
            let genesis = Genesis::generate(&alice).unwrap();
            let repo = genesis.id();
            let manifest = Manifest::of(io::empty()).unwrap();
            let state = State {
                repo,
                default_branch: "refs/heads/main".to_owned(),
                refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
                packs: vec![manifest.id()],
            };
            let store = Store::new(&dir.path().join("data"));
            let mut pack = tempfile::tempfile().unwrap();
            store
                .add(&genesis, &state.sign(&alice), &manifest, &mut pack)
                .unwrap();
            let daemon = Daemon {
                store: Arc::new(store),
                transport: Silent(Loopback {
                    network: network.clone(),
                    node: "alice".into(),
                }),
                waits: Waits {
                    slow: Duration::from_millis(10),
                    give_up: Duration::from_millis(500),
                    ..Waits::default()
                },
                hosted: Mutex::default(),
            };

            assert!(daemon.wait_until_reachable(repo).await.is_err());
            daemon.host(repo).unwrap();
            assert_eq!(daemon.wait_until_reachable(repo).await, Ok(()));

            fs::remove_dir_all(network).unwrap();
            let error = daemon.wait_until_reachable(repo).await.unwrap_err();
            assert!(error.contains("unusually long"), "{error}");
        }
    }
}
