//! Connects nodes through the Tor network, using Arti.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arti_client::config::TorClientConfigBuilder;
use arti_client::status::BlockageKind;
use arti_client::{BootstrapBehavior, DataStream, StreamPrefs, TorClient, TorClientConfig};
use futures::StreamExt;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use tokio::sync::watch;
use tokio::time::timeout;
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

pub struct Tor {
    client: Arc<TorClient<PreferredRuntime>>,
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

fn config(dir: &Path) -> io::Result<TorClientConfig> {
    let mut config = TorClientConfigBuilder::from_directories(dir.join("state"), dir.join("cache"));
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
                tokio::time::sleep(BOOTSTRAP_PAUSE).await;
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
