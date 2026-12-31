//! A peer that takes a while for each chunk, so that a test has time to do something while
//! others download from it. Tests without the loopback transport can't use it.
#![allow(dead_code, reason = "each test program uses only some of this")]

use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use futures::StreamExt;
use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Records, RepoId};
use gittorrent_core::store::Store;
use gittorrent_net::loopback::Loopback;
use gittorrent_net::protocol::{self, Source};
use gittorrent_net::transport::Transport;
use tokio::runtime::{Builder, Runtime};

use crate::common::{Network, Node};

/// How long a peer takes for each chunk. This is far longer than a busy computer needs for
/// the rest, but four chunks still arrive before a node takes the peer for stuck.
pub const PER_CHUNK: Duration = Duration::from_millis(150);

/// Serves what someone else's node has stored.
struct Slow {
    store: Store,
    repo: RepoId,
}

impl Source for Slow {
    fn records(&self) -> io::Result<Records> {
        Ok(self.store.records(self.repo)?.unwrap())
    }

    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
        self.store.manifest(self.repo, pack)
    }

    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        thread::sleep(PER_CHUNK);
        self.store.chunk(self.repo, pack, index)
    }
}

/// An honest peer.
pub struct Peer {
    pub address: OnionAddress,
    /// `None` once it is stopped.
    runtime: Option<Runtime>,
}

impl Peer {
    pub fn new(network: &Network, name: &str, from: &Node, repo: RepoId) -> Self {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let transport = Loopback {
            network: network.dir.path().to_owned(),
            node: name.into(),
        };
        let source = Arc::new(Slow {
            store: Store::new(&from.data_dir()),
            repo,
        });
        let host = {
            let _entered = runtime.enter();
            transport.host(repo).unwrap()
        };
        let mut connections = host.connections;
        runtime.spawn(async move {
            while let Some(mut stream) = connections.next().await {
                let source = source.clone();
                tokio::spawn(async move {
                    let _ = protocol::serve(&mut stream, repo, &*source).await;
                });
            }
        });
        Self {
            address: host.address,
            runtime: Some(runtime),
        }
    }

    /// Closes all of its connections. Nobody can reach it any more.
    pub fn stop(&mut self) {
        self.runtime.take();
    }
}
