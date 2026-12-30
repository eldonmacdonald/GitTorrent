//! TEST ONLY: connects nodes on one computer through Unix sockets, without Tor.

use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::stream;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

use crate::transport::{Host, Network, Transport};

/// Every open address is a socket in `network`, named after the address. While
/// that folder is missing, the network is down.
pub struct Loopback {
    pub network: PathBuf,
    /// Any path that no other node uses, which gives this one its own addresses.
    pub node: PathBuf,
}

impl Transport for Loopback {
    type Stream = UnixStream;

    async fn connect(&self, peer: OnionAddress) -> io::Result<UnixStream> {
        UnixStream::connect(self.network.join(peer.to_string())).await
    }

    fn host(&self, repo: RepoId) -> io::Result<Host<UnixStream>> {
        let mut hasher = DefaultHasher::new();
        (&self.node, repo).hash(&mut hasher);
        let key = [hasher.finish().to_be_bytes(); 4].concat();
        let address = OnionAddress::from_public_key(key.try_into().unwrap());

        let socket = self.network.join(address.to_string());
        let _ = fs::remove_file(&socket);
        let listener = self
            .network
            .exists()
            .then(|| UnixListener::bind(&socket))
            .transpose()?;
        let (_, reachable) = watch::channel(listener.is_some());
        let connections = stream::unfold(listener, async |listener| {
            let Some(open) = &listener else {
                return std::future::pending().await;
            };
            let (stream, _) = open.accept().await.unwrap();
            Some((stream, listener))
        });
        Ok(Host {
            address,
            reachable,
            connections: Box::pin(connections),
        })
    }

    fn problem(&self) -> Option<String> {
        (!self.network.exists()).then(|| "can't connect to the test network".to_owned())
    }

    async fn network(&self) -> Network {
        self.problem().map_or(Network::Connected, Network::Blocked)
    }

    /// Every connection is its own path.
    fn circuit(&self, _stream: &UnixStream) -> Option<String> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        Some(format!("test.{number}"))
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn repo(name: &str) -> RepoId {
        RepoId::parse(&name.repeat(32)).unwrap()
    }

    #[tokio::test]
    async fn connects_only_to_an_open_address() {
        let network = tempfile::tempdir().unwrap();
        let node = |name: &str| Loopback {
            network: network.path().to_owned(),
            node: name.into(),
        };
        let (alice, bob) = (node("alice"), node("bob"));
        assert_eq!(bob.problem(), None);

        let mut host = alice.host(repo("aa")).unwrap();
        assert!(*host.reachable.borrow());
        let mut sent = bob.connect(host.address).await.unwrap();
        sent.write_all(b"hello").await.unwrap();
        drop(sent);
        let mut received = String::new();
        let mut stream = host.connections.next().await.unwrap();
        stream.read_to_string(&mut received).await.unwrap();
        assert_eq!(received, "hello");

        let address = host.address;
        assert_ne!(alice.host(repo("bb")).unwrap().address, address);
        assert_ne!(bob.host(repo("aa")).unwrap().address, address);
        drop(host);
        assert!(bob.connect(address).await.is_err());
        let _host = alice.host(repo("aa")).unwrap();
        assert!(bob.connect(address).await.is_ok());

        drop(network);
        assert!(bob.connect(address).await.is_err());
        assert!(bob.problem().is_some());
        assert!(!*alice.host(repo("aa")).unwrap().reachable.borrow());
    }
}
