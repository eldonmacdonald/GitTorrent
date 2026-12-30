use std::io;

use futures::stream::BoxStream;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

/// The only way to reach other nodes, and to be reached by them.
pub trait Transport: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static;

    /// Connects to `peer` or fails. It must never fall back to a direct
    /// connection. Every connection takes its own path through the network, so
    /// that nothing links it to this node's other ones.
    fn connect(&self, peer: OnionAddress) -> impl Future<Output = io::Result<Self::Stream>> + Send;

    /// Opens the address that belongs to `repo`. It is random, so nothing links
    /// it to this node's other addresses, and the same each time.
    fn host(&self, repo: RepoId) -> io::Result<Host<Self::Stream>>;

    /// Says why no node can be reached, if the network itself is the problem.
    fn problem(&self) -> Option<String>;
}

/// An address where other nodes can reach this one.
pub struct Host<S> {
    pub address: OnionAddress,
    /// Whether other nodes can surely reach the address by now. This can stay
    /// false for minutes after they can.
    pub reachable: watch::Receiver<bool>,
    /// The connections that other nodes open. Dropping this closes the address.
    pub connections: BoxStream<'static, S>,
}
