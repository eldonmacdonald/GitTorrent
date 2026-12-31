//! One DHT node: answers others, and looks things up.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_net::transport::{Host, Transport};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::message::{Answer, Request, receive, send};
use crate::table::{Key, Table};

/// How many nodes keep each entry.
pub const COPIES: usize = 4;

/// How many nodes a lookup asks at once.
const AT_ONCE: usize = 3;

/// The most nodes that an answer names, as in Kademlia. In this small network, that is
/// every node that the one who answers remembers. If it named only the closest few,
/// all of them could have stopped, and many lookups would fail.
const NAMED: usize = 20;

/// How long nodes wait for each other.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// After this long without an answer, a lookup also asks another node.
    pub slow: Duration,
    /// After this long, it gives up on a node.
    pub answer: Duration,
    /// How often to try to reach a new address, until that works.
    pub retry: Duration,
    /// How long connecting to the network itself can take.
    pub network: Duration,
}

impl Waits {
    pub const TOR: Self = Self {
        slow: Duration::from_secs(8),
        answer: Duration::from_secs(60),
        retry: Duration::from_secs(20),
        network: Duration::from_secs(170),
    };
}

pub struct Node<T> {
    pub address: OnionAddress,
    transport: T,
    waits: Waits,
    table: Mutex<Table>,
    entries: Mutex<HashMap<RepoId, Vec<OnionAddress>>>,
}

/// A node that others can reach until this is dropped.
pub struct Running<T> {
    pub node: Arc<Node<T>>,
    serving: JoinHandle<()>,
}

impl<T> Drop for Running<T> {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

/// What a lookup is for.
#[derive(Debug, Clone, Copy)]
enum Goal {
    /// The nodes closest to this one's own place, which get to know it.
    Join(OnionAddress),
    /// The nodes closest to a repo, which should keep its entry.
    Keepers(RepoId),
    /// The first entry for a repo.
    Entry(RepoId),
}

/// How a lookup went.
#[derive(Debug, Clone, Default)]
pub struct Lookup {
    /// Where the repo can be found, if any node said so.
    pub found: Vec<OnionAddress>,
    /// The closest nodes that answered, closest first.
    pub closest: Vec<OnionAddress>,
    /// How many nodes had to be asked one after another, each named by the one before.
    pub steps: usize,
    /// How long each answer took.
    pub answers: Vec<Duration>,
    /// How many nodes didn't answer at all.
    pub failed: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    New,
    Asked(Instant),
    Answered,
    Failed,
}

struct Candidate {
    address: OnionAddress,
    step: usize,
    progress: Progress,
}

impl<T: Transport> Node<T> {
    pub fn start(transport: T, waits: Waits) -> io::Result<Running<T>> {
        // The transport names addresses after repos. This one belongs to none.
        let name = RepoId::parse(&"d4".repeat(32)).ok_or(io::ErrorKind::InvalidInput)?;
        let host = transport.host(name)?;
        let node = Arc::new(Self {
            address: host.address,
            transport,
            waits,
            table: Mutex::new(Table::new(host.address)),
            entries: Mutex::new(HashMap::new()),
        });
        let serving = tokio::spawn(node.clone().serve(host));
        Ok(Running { node, serving })
    }

    async fn serve(self: Arc<Self>, mut host: Host<T::Stream>) {
        // Dropping these ends them.
        let mut connections = JoinSet::new();
        while let Some(mut stream) = host.connections.next().await {
            while connections.try_join_next().is_some() {}
            let node = self.clone();
            connections.spawn(async move {
                let exchange = async {
                    let request = receive(&mut stream).await?;
                    send(&mut stream, &node.answer(request)).await?;
                    // The other side closes the connection once it has the answer.
                    receive::<Request>(&mut stream).await.map(drop)
                };
                let _ = timeout(node.waits.answer, exchange).await;
            });
        }
    }

    fn answer(&self, request: Request) -> Answer {
        match request {
            Request::Join(sender, target) => {
                let closer = self.closest(&Key::of(target));
                self.table.lock().unwrap().add(sender);
                Answer::Closer(closer)
            }
            Request::Find(repo) => match self.entries.lock().unwrap().get(&repo) {
                Some(addresses) => Answer::Found(addresses.clone()),
                None => Answer::Closer(self.closest(&Key::of(repo))),
            },
            Request::Announce(repo, address) => {
                let mut entries = self.entries.lock().unwrap();
                let addresses = entries.entry(repo).or_default();
                if !addresses.contains(&address) {
                    addresses.push(address);
                }
                Answer::Noted
            }
        }
    }

    fn closest(&self, target: &Key) -> Vec<OnionAddress> {
        self.table.lock().unwrap().closest(target, NAMED)
    }

    /// How many other nodes this one remembers.
    pub fn known(&self) -> usize {
        self.table.lock().unwrap().count()
    }

    pub fn knows(&self, node: OnionAddress) -> bool {
        self.table.lock().unwrap().contains(node)
    }

    pub fn keeps(&self, repo: RepoId) -> bool {
        self.entries.lock().unwrap().contains_key(&repo)
    }

    /// Says why no node can be reached, if the network itself is the problem.
    pub fn problem(&self) -> Option<String> {
        self.transport.problem()
    }

    async fn ask(&self, node: OnionAddress, request: &Request) -> io::Result<Answer> {
        let exchange = async {
            let mut stream = self.transport.connect(node).await?;
            send(&mut stream, request).await?;
            receive(&mut stream).await
        };
        timeout(self.waits.answer, exchange).await?
    }

    /// Waits until this node can reach its own address through the network. An attempt
    /// that begins too early can take minutes to fail, so others start alongside it.
    pub async fn wait_until_reachable(&self) {
        let request = Request::Join(self.address, self.address);
        let mut attempts = FuturesUnordered::new();
        loop {
            attempts.push(self.ask(self.address, &request));
            let retry = sleep(self.waits.retry);
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    Some(result) = attempts.next() => if result.is_ok() { return },
                    () = &mut retry => break,
                }
            }
        }
    }

    /// Joins the DHT through nodes that are already in it. Returns how many answered.
    /// It doesn't remember the starting nodes just because it joined through them.
    /// Otherwise every node would remember the same few, and if those stopped, the
    /// others would lose each other.
    pub async fn join(&self, starting: &[OnionAddress]) -> usize {
        let lookup = self.look_up(Goal::Join(self.address), starting).await;
        lookup.answers.len()
    }

    /// Tells the closest nodes to `repo` that it can be found at `address`. Returns how
    /// many keep the entry.
    pub async fn announce(&self, repo: RepoId, address: OnionAddress) -> usize {
        let keepers = self.look_up(Goal::Keepers(repo), &[]).await.closest;
        let request = &Request::Announce(repo, address);
        let tell = keepers.iter().map(|&keeper| self.ask(keeper, request));
        let results = futures::future::join_all(tell).await;
        let noted = |result: &&io::Result<Answer>| matches!(result, Ok(Answer::Noted));
        results.iter().filter(noted).count()
    }

    /// Looks for an address where `repo` can be found.
    pub async fn find(&self, repo: RepoId) -> Lookup {
        self.look_up(Goal::Entry(repo), &[]).await
    }

    /// Asks the closest known nodes, then the closer ones that they name, and so on.
    async fn look_up(&self, goal: Goal, starting: &[OnionAddress]) -> Lookup {
        let target = match goal {
            Goal::Join(address) => Key::of(address),
            Goal::Keepers(repo) | Goal::Entry(repo) => Key::of(repo),
        };
        let mut lookup = Lookup::default();
        let mut candidates = Vec::new();
        // If the closest ones have stopped, it goes on with the others that it remembers.
        let known = self.table.lock().unwrap().closest(&target, usize::MAX);
        self.add_candidates(&mut candidates, &target, known, 1);
        self.add_candidates(&mut candidates, &target, starting.to_vec(), 1);
        let mut requests = FuturesUnordered::new();
        loop {
            let now = Instant::now();
            let slow_at = |candidate: &Candidate| match candidate.progress {
                Progress::Asked(at) => Some(at + self.waits.slow).filter(|&slow| slow > now),
                _ => None,
            };
            while candidates.iter().filter_map(slow_at).count() < AT_ONCE {
                // Only the closest ones that work matter, unless an entry is still missing.
                let wanted = match goal {
                    Goal::Entry(_) => usize::MAX,
                    Goal::Join(_) | Goal::Keepers(_) => COPIES,
                };
                let next = candidates
                    .iter_mut()
                    .filter(|candidate| candidate.progress != Progress::Failed)
                    .take(wanted)
                    .find(|candidate| candidate.progress == Progress::New);
                let Some(next) = next else { break };
                next.progress = Progress::Asked(now);
                let (address, step) = (next.address, next.step);
                requests.push(async move {
                    let request = match goal {
                        Goal::Join(own) => Request::Join(own, own),
                        Goal::Keepers(repo) | Goal::Entry(repo) => Request::Find(repo),
                    };
                    let result = self.ask(address, &request).await;
                    (address, step, now.elapsed(), result)
                });
            }
            let next_slow = candidates.iter().filter_map(slow_at).min();
            let wait = async {
                match next_slow {
                    Some(slow) => sleep_until(slow).await,
                    None => std::future::pending().await,
                }
            };
            let (address, step, took, result) = tokio::select! {
                next = requests.next() => match next {
                    Some(answer) => answer,
                    None => break,
                },
                () = wait => continue,
            };
            let progress = match result {
                Ok(Answer::Closer(nodes)) => {
                    self.add_candidates(&mut candidates, &target, nodes, step + 1);
                    Progress::Answered
                }
                Ok(Answer::Found(addresses)) => {
                    if let Goal::Entry(_) = goal {
                        lookup.answers.push(took);
                        lookup.found = addresses;
                        lookup.steps = step;
                        return lookup;
                    }
                    Progress::Answered
                }
                Ok(Answer::Noted) | Err(_) => Progress::Failed,
            };
            if progress == Progress::Answered {
                lookup.answers.push(took);
                lookup.steps = lookup.steps.max(step);
                if !starting.contains(&address) {
                    self.table.lock().unwrap().add(address);
                }
            } else {
                lookup.failed += 1;
                self.table.lock().unwrap().remove(address);
            }
            for candidate in &mut candidates {
                if candidate.address == address {
                    candidate.progress = progress;
                }
            }
        }
        let answered = candidates
            .iter()
            .filter(|candidate| candidate.progress == Progress::Answered);
        lookup.closest = answered.take(COPIES).map(|node| node.address).collect();
        lookup
    }

    /// Keeps the candidates sorted, closest first.
    fn add_candidates(
        &self,
        candidates: &mut Vec<Candidate>,
        target: &Key,
        nodes: Vec<OnionAddress>,
        step: usize,
    ) {
        for address in nodes {
            let is_known = candidates.iter().any(|known| known.address == address);
            if address != self.address && !is_known {
                candidates.push(Candidate {
                    address,
                    step,
                    progress: Progress::New,
                });
            }
        }
        candidates.sort_by_key(|candidate| Key::of(candidate.address).distance(target));
    }
}
