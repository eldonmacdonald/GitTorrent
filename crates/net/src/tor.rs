//! Connects nodes through the Tor network, using Arti.

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arti_client::config::TorClientConfigBuilder;
use arti_client::status::BlockageKind;
use arti_client::{BootstrapBehavior, DataStream, StreamPrefs, TorClient, TorClientConfig};
use futures::StreamExt;
use gittorrent_core::files::describe;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tor_cell::relaycell::msg::Connected;
use tor_config::ExplicitOrAuto;
use tor_guardmgr::VanguardMode;
use tor_hsservice::StreamRequest;
use tor_hsservice::config::OnionServiceConfigBuilder;
use tor_proto::client::stream::ClientStreamCtrl;
use tor_proto::stream::IncomingStreamRequest;
use tor_rtcompat::PreferredRuntime;

use crate::transport::{Host, Network, Transport};

/// The port on every onion address where GitTorrent answers. Git uses it too.
const PORT: u16 = 9418;

/// How long a relay can take to answer. It usually takes less than a second.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

const BOOTSTRAP_PAUSE: Duration = Duration::from_secs(10);

/// How long an address can take to close. It usually takes a few seconds.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(60);
const CLOSE_PAUSE: Duration = Duration::from_millis(20);

pub struct Tor {
    client: Arc<TorClient<PreferredRuntime>>,
    /// Where Arti keeps what has to outlast this program.
    state: PathBuf,
    /// Whether anything has needed a connection to the Tor network.
    is_used: AtomicBool,
}

impl Tor {
    /// Keeps Tor's keys and other files in `dir`. It connects to the Tor network
    /// only once there is something to host or to connect to.
    pub async fn new(dir: &Path) -> io::Result<Self> {
        // This fails if it was already done, which is fine.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = TorClient::builder()
            .config(config(dir)?)
            .bootstrap_behavior(BootstrapBehavior::OnDemand)
            .create_unbootstrapped_async()
            .await
            .map_err(io::Error::other)?;
        Ok(Self {
            client,
            state: state_dir(dir),
            is_used: AtomicBool::new(false),
        })
    }

    /// Whether the Tor network answers right now. Arti's own status can't tell:
    /// once it has connected, it never says that the connection was lost. This
    /// asks for a stream to a directory, as Arti does all the time, but sends
    /// nothing over it. So no other node or website is involved.
    async fn answers(&self) -> bool {
        let ask = async {
            let netdir = self.client.dirmgr().ok()?.timely_netdir().ok()?;
            let circuits = self.client.circmgr().ok()?;
            let circuit = circuits.get_or_launch_dir((&*netdir).into()).await.ok()?;
            let mut stream = circuit.begin_dir_stream().await.ok()?;
            stream.wait_for_connection().await.ok()
        };
        matches!(timeout(ANSWER_TIMEOUT, ask).await, Ok(Some(())))
    }
}

fn state_dir(dir: &Path) -> PathBuf {
    dir.join("state")
}

/// Takes the lock that Arti holds while an onion service runs, once nothing of the
/// service is left. Until then, it could still write to its files.
async fn wait_until_closed(lock: &Path) -> io::Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)?;
    let wait = async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(()),
                Err(TryLockError::WouldBlock) => sleep(CLOSE_PAUSE).await,
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    };
    timeout(CLOSE_TIMEOUT, wait).await??;
    Ok(file)
}

fn delete_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(describe(e, "can't delete", path)),
        _ => Ok(()),
    }
}

fn config(dir: &Path) -> io::Result<TorClientConfig> {
    let mut config = TorClientConfigBuilder::from_directories(state_dir(dir), dir.join("cache"));
    // The Tor Project recommends these for services that stay up for long.
    let full = ExplicitOrAuto::Explicit(VanguardMode::Full);
    config.vanguards().mode(full);
    config.build().map_err(io::Error::other)
}

impl Transport for Tor {
    type Stream = DataStream;

    async fn connect(&self, peer: OnionAddress) -> io::Result<DataStream> {
        self.is_used.store(true, Ordering::Relaxed);
        let mut prefs = StreamPrefs::new();
        prefs.new_isolation_group();
        self.client
            .connect_with_prefs((peer.to_string(), PORT), &prefs)
            .await
            .map_err(io::Error::other)
    }

    fn host(&self, repo: RepoId) -> io::Result<Host<DataStream>> {
        // Arti makes a random key for each nickname, and keeps it. Nobody else
        // sees the nickname.
        let config = OnionServiceConfigBuilder::default()
            .nickname(repo.to_string().parse().map_err(io::Error::other)?)
            .build()
            .map_err(io::Error::other)?;
        let (service, requests) = self
            .client
            .launch_onion_service(config)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("the onion service is turned off"))?;
        let id = service
            .onion_address()
            .ok_or_else(|| io::Error::other("the onion service has no address"))?;

        self.is_used.store(true, Ordering::Relaxed);
        // The service waits for a connection to Tor, but doesn't start one.
        let client = self.client.clone();
        tokio::spawn(async move {
            while client.bootstrap().await.is_err() {
                sleep(BOOTSTRAP_PAUSE).await;
            }
        });

        let (sender, reachable) = watch::channel(false);
        let mut events = service.status_events();
        tokio::spawn(async move {
            while let Some(status) = events.next().await {
                sender.send_replace(status.state().is_fully_reachable());
            }
        });

        let connections = tor_hsservice::handle_rend_requests(requests)
            .map(accept)
            .buffer_unordered(16)
            .filter_map(std::future::ready)
            .map(move |stream| {
                // The address stays open for as long as something holds this.
                let _ = &service;
                stream
            });
        Ok(Host {
            address: OnionAddress::from_public_key(id.into()),
            reachable,
            connections: Box::pin(connections),
        })
    }

    /// Arti can't do this yet, and names its files after the repo. So whoever gets them
    /// could tell that this node had it.
    async fn forget(&self, repo: RepoId) -> io::Result<()> {
        let services = self.state.join("hss");
        if !services.try_exists()? {
            return Ok(());
        }
        let lock = services.join(format!("{repo}.lock"));
        let describe = |e| describe(e, "can't close the address that belongs to", &lock);
        let _closed = wait_until_closed(&lock).await.map_err(describe)?;
        delete_dir(&self.state.join("keystore/hss").join(repo.to_string()))?;
        delete_dir(&services.join(repo.to_string()))?;
        // Arti makes sure that a lock it takes is still the one with this name.
        fs::remove_file(&lock).map_err(describe)
    }

    fn problem(&self) -> Option<String> {
        let status = self.client.bootstrap_status();
        if status.ready_for_traffic() {
            return None;
        }
        Some(explain(status.blocked().map(|blockage| blockage.kind())))
    }

    async fn network(&self) -> Network {
        let status = self.client.bootstrap_status();
        let blockage = status.blocked().map(|blockage| blockage.kind());
        let is_used = self.is_used.load(Ordering::Relaxed);
        match network(status.ready_for_traffic(), is_used, blockage) {
            Network::Connected if !self.answers().await => Network::Blocked(explain(None)),
            network => network,
        }
    }

    fn circuit(&self, stream: &DataStream) -> Option<String> {
        let tunnel = stream.client_stream_ctrl()?.tunnel()?;
        Some(tunnel.unique_id().display_chan_circ().to_string())
    }
}

/// What Arti's status means.
fn network(is_ready: bool, is_used: bool, blockage: Option<BlockageKind>) -> Network {
    match blockage {
        _ if is_ready => Network::Connected,
        _ if !is_used => Network::Unused,
        None => Network::Connecting,
        blockage => Network::Blocked(explain(blockage)),
    }
}

/// Says why there is no connection to the Tor network, and what to do.
fn explain(blockage: Option<BlockageKind>) -> String {
    match blockage {
        Some(BlockageKind::ClockSkewed) => {
            "can't connect to the Tor network, because this computer's clock is wrong. Correct it, then try again"
        }
        _ => "can't connect to the Tor network. Check the internet connection, and whether something blocks Tor",
    }
    .to_owned()
}

async fn accept(request: StreamRequest) -> Option<DataStream> {
    let to_us = match request.request() {
        IncomingStreamRequest::Begin(begin) => begin.port().get() == PORT,
        _ => false,
    };
    if !to_us {
        // Other onion services do the same, so this doesn't stand out.
        let _ = request.shutdown_circuit();
        return None;
    }
    request.accept(Connected::new_empty()).await.ok()
}

#[cfg(test)]
mod tests {
    use tor_guardmgr::VanguardConfig;

    use super::*;

    #[test]
    fn uses_full_vanguards() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path()).unwrap();
        let vanguards: &VanguardConfig = config.as_ref();
        assert_eq!(vanguards.mode(), VanguardMode::Full);
    }

    #[tokio::test]
    async fn tor_is_unused_until_something_needs_it() {
        let dir = tempfile::tempdir().unwrap();
        let tor = Tor::new(dir.path()).await.unwrap();
        assert_eq!(tor.network().await, Network::Unused);
    }

    /// Every file and folder in `dir` that is named after something with `name` in it.
    fn named(dir: &Path, name: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(named(&path, name));
            }
            if path.file_name().unwrap().to_str().unwrap().contains(name) {
                found.push(path);
            }
        }
        found.sort();
        found
    }

    // Like the daemon, this has several threads. It passes without the internet too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forgotten_address_leaves_nothing_behind_and_never_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let tor = Tor::new(dir.path()).await.unwrap();
        let [repo, other] = ["aa", "bb"].map(|id| RepoId::parse(&id.repeat(32)).unwrap());
        // There is nothing to forget yet.
        tor.forget(repo).await.unwrap();

        let host = tor.host(repo).unwrap();
        let kept = tor.host(other).unwrap();
        let address = host.address;
        assert!(!named(dir.path(), &repo.to_string()).is_empty());
        let others = named(dir.path(), &other.to_string());
        drop(host);
        tor.forget(repo).await.unwrap();
        assert_eq!(named(dir.path(), &repo.to_string()), Vec::<PathBuf>::new());
        assert_eq!(named(dir.path(), &other.to_string()), others);

        // The same program can host it again.
        let again = tor.host(repo).unwrap();
        assert_ne!(again.address, address);
        let other_address = kept.address;
        drop(kept);
        // It takes a moment until this one is closed.
        let reopened = loop {
            match tor.host(other) {
                Ok(host) => break host.address,
                Err(_) => sleep(CLOSE_PAUSE).await,
            }
        };
        assert_eq!(reopened, other_address);
    }

    #[test]
    fn says_whether_tor_is_connected() {
        assert_eq!(network(true, true, None), Network::Connected);
        assert_eq!(network(false, false, None), Network::Unused);
        assert_eq!(network(false, true, None), Network::Connecting);
        for (kind, reason) in [
            (BlockageKind::ClockSkewed, "clock is wrong"),
            (BlockageKind::Offline, "Check the internet connection"),
        ] {
            let Network::Blocked(blocked) = network(false, true, Some(kind)) else {
                panic!("{reason}");
            };
            assert!(blocked.contains(reason), "{blocked}");
        }
    }
}
