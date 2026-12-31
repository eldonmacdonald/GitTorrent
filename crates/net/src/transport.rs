use std::io;

use futures::stream::BoxStream;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use serde::{Deserialize, Serialize};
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

    /// Deletes everything that was kept for the address of `repo`, whose `Host` must
    /// have been dropped. If the repo is hosted again, it gets a new address.
    fn forget(&self, _repo: RepoId) -> impl Future<Output = io::Result<()>> + Send {
        async { Ok(()) }
    }

    /// Says why no node can be reached, if the network itself is the problem.
    fn problem(&self) -> Option<String>;

    /// Finds out whether this node is connected to the network now. This can take
    /// a few seconds.
    fn network(&self) -> impl Future<Output = Network> + Send;

    /// Names the path that a connection takes through the network. No other path
    /// ever gets the same name while this program runs. Returns `None` if the
    /// connection is already closed.
    fn circuit(&self, stream: &Self::Stream) -> Option<String>;

    /// Gets told what went wrong. If it was a single peer's fault, that peer is
    /// named and was dropped.
    fn report(&self, _peer: Option<OnionAddress>, _reason: &str) {}
}

/// Whether this node is connected to the network through which nodes reach each
/// other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Network {
    Connected,
    /// Nothing has needed a connection yet.
    Unused,
    Connecting,
    /// Connecting fails, for the reason to tell the user.
    Blocked(String),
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
