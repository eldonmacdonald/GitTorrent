//! Remembers what this node's connections were used for, and what went wrong, so
//! that `gittorrent status` can show it. It is kept only in memory, since on disk
//! it would be a record of when the user did what.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{PatchId, RepoId};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::transport::{Host, Network, Transport};

/// How long a circuit is remembered after its last use.
const REMEMBER_CIRCUITS: Duration = Duration::from_secs(60 * 60);
/// How long a problem counts as recent.
const REMEMBER_PROBLEMS: Duration = Duration::from_secs(24 * 60 * 60);

/// These keep others from filling up the memory. The oldest are forgotten first.
const MAX_CIRCUITS: usize = 10_000;
const MAX_PROBLEMS: usize = 100;

/// Why a connection was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    GetState,
    Download,
    /// Finding out whether others can reach this node's own address.
    CheckAddress,
    /// Asking who else shares the repo, and telling this node's own address.
    FindPeers,
    /// Giving others the official state with this number, which was pushed here.
    SendUpdate(u64),
    /// Getting the patches that others have.
    GetPatches,
    /// Giving others this patch, which was submitted here.
    SendPatch(PatchId),
    /// Another node opened it.
    Serve,
}

/// Someone who is connected to this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub repo: RepoId,
    /// Unknown if the peer opened the connection. Tor doesn't tell who it is.
    pub address: Option<OnionAddress>,
}

/// A path through the Tor network, and what it was used for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Circuit {
    pub id: String,
    pub repo: RepoId,
    pub purpose: Purpose,
    pub opened: SystemTime,
    /// When the last connection over it was closed.
    pub closed: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// When it happened last.
    pub time: SystemTime,
    pub repo: RepoId,
    /// Who caused it, if it was a single peer. That peer was dropped.
    pub peer: Option<OnionAddress>,
    pub reason: String,
}

/// Everything that is remembered, with the oldest first.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub peers: Vec<Peer>,
    pub circuits: Vec<Circuit>,
    pub problems: Vec<Problem>,
}

#[derive(Default)]
pub struct Monitor(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    connections: Vec<Connection>,
    next: u64,
    circuits: VecDeque<Circuit>,
    problems: VecDeque<Problem>,
}

/// One that is open now.
struct Connection {
    number: u64,
    peer: Option<OnionAddress>,
    repo: RepoId,
    purpose: Purpose,
    circuit: Option<String>,
}

impl Monitor {
    pub fn activity(&self) -> Activity {
        let mut inner = self.0.lock().unwrap();
        inner.forget(SystemTime::now());
        // Several connections to one address are to the same peer.
        let mut seen = HashSet::new();
        let peers = inner
            .connections
            .iter()
            .filter(|connection| connection.purpose != Purpose::CheckAddress)
            .map(|connection| Peer {
                repo: connection.repo,
                address: connection.peer,
            })
            .filter(|peer| peer.address.is_none() || seen.insert((peer.repo, peer.address)))
            .collect();
        Activity {
            peers,
            circuits: inner.circuits.iter().cloned().collect(),
            problems: inner.problems.iter().cloned().collect(),
        }
    }

    /// Remembers something that went wrong. If it happened before, only the time
    /// changes.
    pub fn report(&self, repo: RepoId, peer: Option<OnionAddress>, reason: &str) {
        self.0
            .lock()
            .unwrap()
            .report(SystemTime::now(), repo, peer, reason);
    }

    /// Forgets everything about a repo that this node doesn't have any more.
    pub fn forget(&self, repo: RepoId) {
        let mut inner = self.0.lock().unwrap();
        inner.connections.retain(|open| open.repo != repo);
        inner.circuits.retain(|circuit| circuit.repo != repo);
        inner.problems.retain(|problem| problem.repo != repo);
    }

    fn open(&self, connection: Connection) -> u64 {
        self.0.lock().unwrap().open(SystemTime::now(), connection)
    }

    fn close(&self, number: u64) {
        self.0.lock().unwrap().close(SystemTime::now(), number);
    }
}

impl Inner {
    fn report(&mut self, time: SystemTime, repo: RepoId, peer: Option<OnionAddress>, reason: &str) {
        self.problems
            .retain(|old| (old.repo, old.peer, &old.reason[..]) != (repo, peer, reason));
        self.problems.push_back(Problem {
            time,
            repo,
            peer,
            reason: reason.to_owned(),
        });
        self.forget(time);
    }

    fn open(&mut self, time: SystemTime, mut connection: Connection) -> u64 {
        self.next += 1;
        connection.number = self.next;
        if let Some(id) = &connection.circuit {
            // Tor can use one circuit for several connections from the same peer.
            let known = self.circuits.iter_mut().find(|circuit| {
                (&circuit.id, circuit.repo, circuit.purpose)
                    == (id, connection.repo, connection.purpose)
            });
            match known {
                Some(circuit) => circuit.closed = None,
                None => self.circuits.push_back(Circuit {
                    id: id.clone(),
                    repo: connection.repo,
                    purpose: connection.purpose,
                    opened: time,
                    closed: None,
                }),
            }
        }
        self.connections.push(connection);
        self.forget(time);
        self.next
    }

    fn close(&mut self, time: SystemTime, number: u64) {
        let index = self.connections.iter().position(|c| c.number == number);
        let Some(index) = index else { return };
        let closed = self.connections.remove(index);
        let key = |c: &Connection| (c.circuit.clone(), c.repo, c.purpose);
        if self
            .connections
            .iter()
            .any(|open| key(open) == key(&closed))
        {
            return;
        }
        for circuit in &mut self.circuits {
            if (Some(&circuit.id), circuit.repo, circuit.purpose)
                == (closed.circuit.as_ref(), closed.repo, closed.purpose)
            {
                circuit.closed = Some(time);
            }
        }
    }

    fn forget(&mut self, now: SystemTime) {
        // Fails if the clock was set back, which makes nothing old.
        let is_older = |time, limit| now.duration_since(time).is_ok_and(|age| age > limit);
        self.circuits.retain(|circuit| {
            !circuit
                .closed
                .is_some_and(|closed| is_older(closed, REMEMBER_CIRCUITS))
        });
        self.problems
            .retain(|problem| !is_older(problem.time, REMEMBER_PROBLEMS));
        let extra = self.circuits.len().saturating_sub(MAX_CIRCUITS);
        self.circuits.drain(..extra);
        let extra = self.problems.len().saturating_sub(MAX_PROBLEMS);
        self.problems.drain(..extra);
    }
}

/// A transport that tells a monitor about every connection. All of them are for
/// one repo.
pub struct Monitored<T> {
    pub transport: Arc<T>,
    pub monitor: Arc<Monitor>,
    pub repo: RepoId,
    /// What the connections that this node opens are for.
    pub purpose: Purpose,
}

impl<T: Transport> Monitored<T> {
    fn watch(
        transport: &T,
        monitor: &Arc<Monitor>,
        stream: T::Stream,
        (peer, repo, purpose): (Option<OnionAddress>, RepoId, Purpose),
    ) -> MonitoredStream<T::Stream> {
        let number = monitor.open(Connection {
            number: 0,
            peer,
            repo,
            purpose,
            circuit: transport.circuit(&stream),
        });
        MonitoredStream {
            stream,
            number,
            monitor: monitor.clone(),
        }
    }
}

impl<T: Transport> Transport for Monitored<T> {
    type Stream = MonitoredStream<T::Stream>;

    async fn connect(&self, peer: OnionAddress) -> io::Result<Self::Stream> {
        let stream = self.transport.connect(peer).await?;
        let usage = (Some(peer), self.repo, self.purpose);
        Ok(Self::watch(&self.transport, &self.monitor, stream, usage))
    }

    fn host(&self, repo: RepoId) -> io::Result<Host<Self::Stream>> {
        let host = self.transport.host(repo)?;
        let (transport, monitor) = (self.transport.clone(), self.monitor.clone());
        let usage = (None, repo, Purpose::Serve);
        let connections = host
            .connections
            .map(move |stream| Self::watch(&transport, &monitor, stream, usage));
        Ok(Host {
            address: host.address,
            reachable: host.reachable,
            connections: connections.boxed(),
        })
    }

    async fn forget(&self, repo: RepoId) -> io::Result<()> {
        self.transport.forget(repo).await
    }

    fn problem(&self) -> Option<String> {
        self.transport.problem()
    }

    async fn network(&self) -> Network {
        self.transport.network().await
    }

    fn circuit(&self, stream: &Self::Stream) -> Option<String> {
        self.transport.circuit(&stream.stream)
    }

    fn report(&self, peer: Option<OnionAddress>, reason: &str) {
        self.monitor.report(self.repo, peer, reason);
    }
}

/// Counts as open until it is dropped.
pub struct MonitoredStream<S> {
    stream: S,
    number: u64,
    monitor: Arc<Monitor>,
}

impl<S> Drop for MonitoredStream<S> {
    fn drop(&mut self) {
        self.monitor.close(self.number);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for MonitoredStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(context, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for MonitoredStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(context, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const MINUTE: Duration = Duration::from_secs(60);

    fn repo(name: &str) -> RepoId {
        RepoId::parse(&name.repeat(32)).unwrap()
    }

    fn address(byte: u8) -> OnionAddress {
        OnionAddress::from_public_key([byte; 32])
    }

    fn connection(peer: Option<u8>, purpose: Purpose, circuit: &str) -> Connection {
        Connection {
            number: 0,
            peer: peer.map(address),
            repo: repo("aa"),
            purpose,
            circuit: Some(circuit.to_owned()),
        }
    }

    #[test]
    fn a_circuit_is_remembered_for_an_hour_after_its_last_use() {
        let mut inner = Inner::default();
        let start = SystemTime::now();
        let ids = |inner: &mut Inner, now| {
            inner.forget(now);
            let ids: Vec<_> = inner.circuits.iter().map(|c| c.id.clone()).collect();
            ids.join(" ")
        };
        let first = inner.open(start, connection(Some(1), Purpose::Download, "1"));
        let second = inner.open(start, connection(None, Purpose::Serve, "2"));
        let same = inner.open(start, connection(None, Purpose::Serve, "2"));
        assert_eq!(ids(&mut inner, start), "1 2");

        inner.close(start, first);
        inner.close(start, second);
        assert_eq!(inner.circuits[0].closed, Some(start));
        assert_eq!(inner.circuits[1].closed, None);
        assert_eq!(ids(&mut inner, start + HOUR), "1 2");
        // It is still in use, however old it is.
        assert_eq!(ids(&mut inner, start + HOUR + MINUTE), "2");
        inner.close(start + 5 * HOUR, same);
        assert_eq!(ids(&mut inner, start + 6 * HOUR), "2");
        assert_eq!(ids(&mut inner, start + 6 * HOUR + MINUTE), "");
    }

    #[test]
    fn a_circuit_that_two_repos_share_is_listed_for_both() {
        let mut inner = Inner::default();
        let now = SystemTime::now();
        for repo in [repo("aa"), repo("bb")] {
            let connection = Connection {
                repo,
                ..connection(Some(1), Purpose::GetState, "1")
            };
            inner.open(now, connection);
        }
        let repos: Vec<_> = inner.circuits.iter().map(|c| c.repo).collect();
        assert_eq!(repos, [repo("aa"), repo("bb")]);
    }

    #[test]
    fn peers_are_counted_once_and_only_while_they_are_connected() {
        let monitor = Monitor::default();
        let open = |peer, purpose| monitor.open(connection(peer, purpose, "1"));
        let numbers = [
            open(Some(1), Purpose::Download),
            open(Some(1), Purpose::GetState),
            open(Some(2), Purpose::Download),
            open(None, Purpose::Serve),
            open(None, Purpose::Serve),
            // This is the node itself.
            open(Some(3), Purpose::CheckAddress),
        ];
        let addresses = || {
            let peers = monitor.activity().peers;
            peers.iter().map(|peer| peer.address).collect::<Vec<_>>()
        };
        let (one, two) = (Some(address(1)), Some(address(2)));
        assert_eq!(addresses(), [one, two, None, None]);
        monitor.close(numbers[0]);
        assert_eq!(addresses(), [one, two, None, None]);
        monitor.close(numbers[1]);
        monitor.close(numbers[3]);
        assert_eq!(addresses(), [two, None]);
    }

    #[test]
    fn nothing_is_left_of_a_repo_that_is_forgotten() {
        let monitor = Monitor::default();
        let open = |repo| {
            let connection = connection(Some(1), Purpose::Download, "1");
            monitor.report(repo, None, "bad");
            monitor.open(Connection { repo, ..connection })
        };
        let [number, _] = [repo("aa"), repo("bb")].map(open);
        monitor.forget(repo("aa"));
        // Its connections can end later.
        monitor.close(number);
        let activity = monitor.activity();
        let peers: Vec<_> = activity.peers.iter().map(|p| p.repo).collect();
        let circuits: Vec<_> = activity.circuits.iter().map(|c| c.repo).collect();
        let problems: Vec<_> = activity.problems.iter().map(|p| p.repo).collect();
        assert_eq!(
            [peers, circuits, problems],
            [[repo("bb")], [repo("bb")], [repo("bb")]]
        );
    }

    #[test]
    fn problems_are_remembered_for_a_day_and_listed_once() {
        let mut inner = Inner::default();
        let start = SystemTime::now();
        inner.report(start, repo("aa"), Some(address(1)), "bad");
        inner.report(start, repo("aa"), None, "bad");
        inner.report(start + HOUR, repo("aa"), Some(address(1)), "bad");
        let times = |inner: &Inner| inner.problems.iter().map(|p| p.time).collect::<Vec<_>>();
        assert_eq!(times(&inner), [start, start + HOUR]);
        inner.forget(start + 24 * HOUR + MINUTE);
        assert_eq!(times(&inner), [start + HOUR]);
    }

    #[test]
    fn nobody_can_fill_up_the_memory() {
        let mut inner = Inner::default();
        let now = SystemTime::now();
        for i in 0..=MAX_CIRCUITS {
            let number = inner.open(now, connection(None, Purpose::Serve, &i.to_string()));
            inner.close(now, number);
        }
        assert_eq!(inner.circuits.len(), MAX_CIRCUITS);
        assert_eq!(inner.circuits[0].id, "1");
        for i in 0..=MAX_PROBLEMS {
            inner.report(now, repo("aa"), None, &i.to_string());
        }
        assert_eq!(inner.problems.len(), MAX_PROBLEMS);
        assert_eq!(inner.problems[0].reason, "1");
    }
}
