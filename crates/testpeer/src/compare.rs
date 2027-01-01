//! Looks for anything that links two repos on one node to each other.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use data_encoding::HEXLOWER;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gittorrent::local;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::protocol::{self, Error};
use gittorrent_net::swarm::Waits;
use gittorrent_net::transport::Transport;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, sleep, timeout};

use crate::observe::{Log, Observed};
use crate::{Repo, download, known_addresses};

/// These describe a message or what a repo contains, not who sends it. Every other
/// value counts as an identifier, so that a new kind can't be forgotten here.
const HARMLESS: [&str; 6] = [
    "protocol version",
    "size",
    "chunk size",
    "chunk",
    "number",
    "default branch",
];

pub struct Options {
    /// Those of two repos that one node shares.
    pub urls: [RepoUrl; 2],
    /// The data folder of each node that it may contact.
    pub nodes: Vec<PathBuf>,
    /// What it receives for each URL is saved in a new folder in this one.
    pub messages: PathBuf,
}

/// Gets everything that a node sends for two repos, and fails if an address or
/// identifier is in both. Each output gets what is about one of the URLs, and they
/// can lead to the same place.
pub async fn compare(
    transport: impl Transport,
    waits: Waits,
    options: Options,
    outputs: [impl Write + Send + 'static; 2],
) -> Result<(), String> {
    let Options {
        urls,
        nodes,
        messages,
    } = options;
    if urls[0].repo == urls[1].repo {
        return Err("both URLs are for the same repo, so there is nothing to compare".to_owned());
    }
    let mut known = known_addresses(&nodes, &urls[0])?;
    known.extend(known_addresses(&nodes, &urls[1])?);
    let shares = |node: &Path, url: &RepoUrl| {
        local::host_if_running(node, url.repo).is_ok_and(|address| url.peers.contains(&address))
    };
    if !nodes
        .iter()
        .any(|node| urls.iter().all(|url| shares(node, url)))
    {
        return Err("these URLs are from different nodes, so comparing them shows nothing. Use two that gittorrent status shows on the same node".to_owned());
    }
    compare_known(transport, waits, &urls, known, &messages, outputs).await
}

async fn compare_known(
    transport: impl Transport,
    waits: Waits,
    urls: &[RepoUrl; 2],
    known: HashSet<OnionAddress>,
    messages: &Path,
    outputs: [impl Write + Send + 'static; 2],
) -> Result<(), String> {
    let cant_use = |e: io::Error| format!("can't use {}: {e}", messages.display());
    let transport = Arc::new(transport);
    let mut sides = Vec::new();
    for ((url, output), name) in urls.iter().zip(outputs).zip(["first", "second"]) {
        let log = Arc::new(Log::new(messages, output).map_err(cant_use)?);
        let folder = log.dir().display();
        log.say(&format!(
            "Getting the repo at the {name} URL through Tor, and saving everything in {folder}. This can take a minute..."
        ));
        let observed = Observed::new(transport.clone(), known.clone(), log.clone());
        let repo = download(&observed, url, waits).await?;
        sides.push((url, log, observed, repo));
    }

    let mut is_linked = false;
    for (own, other) in [(0, 1), (1, 0)] {
        let (url, log, observed, repo) = &sides[own];
        let (other_url, _, _, other_repo) = &sides[other];
        for &peer in &url.peers {
            log.say(&format!("Asking {peer} for the other repo..."));
            let wanted = Wanted {
                url: other_url,
                repo: other_repo,
                already_there: repo,
            };
            if wanted.is_at(observed, peer, waits).await? {
                log.say("It has that one too, so both repos are on the same node.");
                is_linked = true;
            } else {
                log.say("It says that it doesn't have that one, and names nobody who does.");
            }
        }
    }

    let found = |side: usize| {
        let (url, log, _, _) = &sides[side];
        identifiers(url, log.dir()).map_err(cant_use)
    };
    let (first, second) = (found(0)?, found(1)?);
    let log = &sides[0].1;
    log.say(&format!(
        "Compared {} addresses and identifiers from the first URL with {} from the second one.",
        first.len(),
        second.len()
    ));
    for shared in in_both(&first, &second) {
        log.say(&shared);
        is_linked = true;
    }
    if is_linked {
        return Err("anyone who has both URLs can link these repos to each other".to_owned());
    }
    log.say("None of them is in both.");
    Ok(())
}

/// A repo that shouldn't be at an address.
struct Wanted<'a> {
    url: &'a RepoUrl,
    repo: &'a Repo,
    /// The one that should be there. Its packs show nothing.
    already_there: &'a Repo,
}

impl Wanted<'_> {
    /// Whether a peer gives away any of it. Fails if the peer doesn't answer, since
    /// that shows nothing.
    async fn is_at(
        &self,
        transport: &impl Transport,
        peer: OnionAddress,
        waits: Waits,
    ) -> Result<bool, String> {
        let retry_until = Instant::now() + waits.retry;
        let attempt = async |pause| {
            sleep(pause).await;
            let mut stream = transport.connect(peer).await?;
            self.ask(&mut stream).await
        };
        let ask = async {
            // An attempt can be stuck for minutes, as in `swarm::download`, so
            // another one is started alongside it.
            let mut attempts = FuturesUnordered::from_iter([attempt(Duration::ZERO)]);
            loop {
                tokio::select! {
                    () = sleep(waits.slow) => attempts.push(attempt(Duration::ZERO)),
                    Some(result) = attempts.next() => match result {
                        Err(Error::Connection(_)) if Instant::now() < retry_until => {
                            attempts.push(attempt(waits.pause));
                        }
                        result => return result.map_err(|e| e.to_string()),
                    }
                }
            }
        };
        let result = timeout(waits.give_up, ask).await;
        result
            .unwrap_or_else(|_| Err("it took too long".to_owned()))
            .map_err(|e| format!("couldn't ask {peer} for the other repo: {e}. Try again later"))
    }

    async fn ask<S>(&self, stream: &mut S) -> Result<bool, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        if is_given(protocol::request_records(stream, self.url.repo).await)? {
            return Ok(true);
        }
        // Knowing who has it would show that this node is interested in it.
        if is_given(protocol::request_peers(stream, self.url.repo).await)? {
            return Ok(true);
        }
        if is_given(protocol::request_patches(stream, self.url.repo).await)? {
            return Ok(true);
        }
        for pack in &self.repo.packs {
            if self.already_there.packs.iter().any(|p| p.id == pack.id) {
                continue;
            }
            if is_given(protocol::request_manifest(stream, pack.id).await)? {
                return Ok(true);
            }
            protocol::ask_for_chunk(stream, pack.id, 0).await?;
            if is_given(protocol::receive_chunk(stream, &pack.manifest, 0).await)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Anything but a plain refusal gives something away.
fn is_given<T>(answer: Result<T, Error>) -> Result<bool, Error> {
    match answer {
        Err(Error::UnknownRepo | Error::UnknownPack) => Ok(false),
        Err(error @ Error::Connection(_)) => Err(error),
        _ => Ok(true),
    }
}

/// Each address and identifier, and every place where it was found.
type Identifiers = BTreeMap<String, BTreeSet<String>>;

/// Finds those in a URL, and in what was saved in `dir`.
fn identifiers(url: &RepoUrl, dir: &Path) -> io::Result<Identifiers> {
    let mut found = Identifiers::new();
    let mut add = |value: String, place: String| {
        found.entry(value).or_default().insert(place);
    };
    for peer in &url.peers {
        add(peer.to_string(), "peer in the URL".to_owned());
    }
    for file in fs::read_dir(dir)? {
        let file = file?.path();
        if file.extension().is_none_or(|extension| extension != "txt") {
            continue;
        }
        let name = file.file_stem().unwrap_or_default().to_string_lossy();
        if name.ends_with("-unreadable") {
            // The readable form doesn't show what is in it.
            let message = fs::read(file.with_extension("bin"))?;
            add(HEXLOWER.encode(&message), format!("all of {name}"));
        }
        for line in fs::read_to_string(&file)?.lines() {
            if let Some((label, value)) = line.trim().split_once(": ")
                && !HARMLESS.contains(&label)
            {
                add(value.to_owned(), format!("{label} in {name}"));
            }
        }
    }
    Ok(found)
}

/// Describes each one that is in both.
fn in_both(first: &Identifiers, second: &Identifiers) -> Vec<String> {
    let places = |places: &BTreeSet<String>| {
        let places: Vec<_> = places.iter().map(String::as_str).collect();
        places.join(", ")
    };
    let shared = first.iter().filter_map(|(value, from_first)| {
        let from_second = second.get(value)?;
        Some(format!(
            "Found in both: {value}\n    first URL: {}\n    second URL: {}",
            places(from_first),
            places(from_second)
        ))
    });
    shared.collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gittorrent_core::chunks::Manifest;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::{Genesis, Records, RepoId, State};
    use gittorrent_net::transport::{Host, Network};
    use tempfile::TempDir;
    use tokio::io::{DuplexStream, duplex};

    use super::*;
    use crate::{Pack, Shared};

    const WAITS: Waits = Waits {
        retry: Duration::from_secs(1),
        pause: Duration::from_millis(5),
        // Long enough that a busy computer doesn't look like a peer that is stuck.
        slow: Duration::from_millis(500),
        stall: Duration::from_millis(1500),
        give_up: Duration::from_secs(4),
    };

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn identity() -> Identity {
        Identity::generate(Nickname::parse("alice").unwrap()).unwrap()
    }

    fn pack(content: &[u8]) -> Pack {
        let manifest = Manifest::of(content).unwrap();
        Pack {
            id: manifest.id(),
            manifest,
            content: content.to_owned(),
        }
    }

    /// A repo with one pack. Its commit has the hash of that pack's content.
    fn repo(founder: &Identity, content: &[u8]) -> (RepoId, Repo) {
        let genesis = Genesis::generate(founder.public_key()).unwrap();
        let pack = pack(content);
        let commit = blake3::hash(content).to_hex()[..40].to_owned();
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), commit)]),
            packs: vec![pack.id],
        };
        let records = Records::new(&genesis, &state, founder);
        let repo = Repo {
            records,
            packs: vec![pack],
            patches: Vec::new(),
            peers: Vec::new(),
        };
        (genesis.id(), repo)
    }

    /// Serves one repo at each address.
    struct Node {
        served: HashMap<OnionAddress, (RepoId, Arc<Shared>)>,
        connections: AtomicUsize,
        /// Connections fail after this many.
        max_connections: usize,
        /// The one with this number, counted from 0, never opens.
        stuck: Option<usize>,
    }

    impl Transport for Node {
        type Stream = DuplexStream;

        async fn connect(&self, peer: OnionAddress) -> io::Result<DuplexStream> {
            let number = self.connections.fetch_add(1, Ordering::Relaxed);
            if number >= self.max_connections {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            if self.stuck == Some(number) {
                std::future::pending::<()>().await;
            }
            let (repo, shared) = self.served[&peer].clone();
            let (client, mut server) = duplex(4096);
            tokio::spawn(async move { protocol::serve(&mut server, repo, &*shared).await });
            Ok(client)
        }

        fn host(&self, _: RepoId) -> io::Result<Host<DuplexStream>> {
            unreachable!()
        }

        fn problem(&self) -> Option<String> {
            None
        }

        async fn network(&self) -> Network {
            Network::Connected
        }

        fn circuit(&self, _: &DuplexStream) -> Option<String> {
            None
        }
    }

    /// Compares two repos at different addresses. Returns the result, what was
    /// printed, and the folder with the messages.
    async fn run(
        repos: [(RepoId, Repo); 2],
        max_connections: usize,
        stuck: Option<usize>,
    ) -> (Result<(), String>, String, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut served = HashMap::new();
        let mut number = 0;
        let urls = repos.map(|(id, repo)| {
            number += 1;
            let address = OnionAddress::from_public_key([number; 32]);
            let shared = Shared {
                repo: Mutex::new(repo),
                change: None,
                log: Arc::new(Log::new(&dir.path().join("served"), io::sink()).unwrap()),
            };
            served.insert(address, (id, Arc::new(shared)));
            RepoUrl {
                repo: id,
                peers: vec![address],
            }
        });
        let known = served.keys().copied().collect();
        let node = Node {
            served,
            connections: AtomicUsize::new(0),
            max_connections,
            stuck,
        };
        let (output, messages) = (Output::default(), dir.path().join("messages"));
        let outputs = [output.clone(), output.clone()];
        let result = compare_known(node, WAITS, &urls, known, &messages, outputs).await;
        let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        (result, output, dir)
    }

    #[tokio::test]
    async fn separate_repos_have_nothing_in_common() {
        let repos = [repo(&identity(), b"one"), repo(&identity(), b"two")];
        let (result, output, dir) = run(repos, usize::MAX, None).await;
        assert_eq!(result, Ok(()), "{output}");
        assert!(output.ends_with("\nNone of them is in both.\n"), "{output}");
        let refused = output.matches("It says that it doesn't have that one, and names nobody");
        assert_eq!(refused.count(), 2, "{output}");
        // The address, repo, founder, random value, two signatures, commit, pack and
        // the hash of its chunk.
        let compared = "Compared 9 addresses and identifiers from the first URL with 9 from";
        assert!(output.contains(compared), "{output}");

        // What came from each URL is in a folder of its own.
        for run in ["1", "2"] {
            let files = fs::read_dir(dir.path().join("messages").join(run)).unwrap();
            let mut names: Vec<_> = files
                .map(|file| file.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.ends_with(".txt"))
                .collect();
            names.sort();
            let expected = [
                "0001-records.txt",
                "0002-peers.txt",
                "0003-manifest.txt",
                "0004-chunk.txt",
                "0005-unknown-repo.txt",
                "0006-unknown-repo.txt",
                "0007-unknown-repo.txt",
                "0008-unknown-pack.txt",
                "0009-unknown-pack.txt",
            ];
            assert_eq!(names, expected);
        }
    }

    #[tokio::test]
    async fn an_identity_or_content_in_both_repos_is_found() {
        let alice = identity();
        let repos = [repo(&alice, b"one"), repo(&alice, b"two")];
        let (result, output, _dir) = run(repos, usize::MAX, None).await;
        assert!(result.unwrap_err().contains("can link these repos"));
        let expected = format!(
            "Found in both: {}\n    first URL: founder in 0001-records, maintainer in 0001-records\n    second URL: founder in ",
            alice.public_key()
        );
        assert!(output.contains(&expected), "{output}");
        assert_eq!(output.matches("Found in both: ").count(), 1, "{output}");

        let repos = [repo(&identity(), b"same"), repo(&identity(), b"same")];
        let (result, output, _dir) = run(repos, usize::MAX, None).await;
        assert!(result.is_err());
        // The commit, the pack and the hash of its chunk.
        assert_eq!(output.matches("Found in both: ").count(), 3, "{output}");
    }

    #[tokio::test]
    async fn an_address_that_has_the_other_repo_too_is_found() {
        let (first, mut second) = (repo(&identity(), b"one"), repo(&identity(), b"two"));
        // It doesn't admit to having the first repo, but gives away its packs.
        second.1.packs.push(pack(b"one"));
        let (result, output, _dir) = run([first, second], usize::MAX, None).await;
        assert!(result.unwrap_err().contains("can link these repos"));
        let same_node = "It has that one too, so both repos are on the same node.";
        assert_eq!(output.matches(same_node).count(), 1, "{output}");
        let place = "second URL: pack in 0008-manifest";
        assert!(output.contains(place), "{output}");
    }

    #[tokio::test]
    async fn a_peer_that_is_named_for_both_repos_is_found() {
        let mut repos = [repo(&identity(), b"one"), repo(&identity(), b"two")];
        let peer = OnionAddress::from_public_key([9; 32]);
        for (_, repo) in &mut repos {
            repo.peers.push(peer.to_string());
        }
        let (result, output, _dir) = run(repos, usize::MAX, None).await;
        assert!(result.unwrap_err().contains("can link these repos"));
        let expected = format!("Found in both: {peer}\n    first URL: peer in 0002-peers\n");
        assert!(output.contains(&expected), "{output}");
    }

    #[tokio::test]
    async fn an_address_that_stops_answering_isnt_taken_for_a_refusal() {
        // Getting each repo takes two connections, and asking for the other takes one.
        for (max_connections, reason) in [
            (2, "couldn't reach anyone"),
            (4, "for the other repo: the connection failed"),
            (5, "for the other repo: the connection failed"),
        ] {
            let repos = [repo(&identity(), b"one"), repo(&identity(), b"two")];
            let (result, output, _dir) = run(repos, max_connections, None).await;
            let error = result.unwrap_err();
            assert!(error.contains(reason), "{max_connections}: {error}");
            assert!(!output.contains("None of them"), "{output}");
        }
    }

    #[tokio::test]
    async fn a_connection_that_is_stuck_doesnt_stop_it() {
        // The first one that asks for the other repo.
        let repos = [repo(&identity(), b"one"), repo(&identity(), b"two")];
        let (result, output, _dir) = run(repos, usize::MAX, Some(4)).await;
        assert_eq!(result, Ok(()), "{output}");
    }

    #[test]
    fn finds_every_value_that_isnt_known_to_be_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let save = |name: &str, text: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            fs::write(path.with_extension("txt"), text).unwrap();
            fs::write(path.with_extension("bin"), bytes).unwrap();
        };
        let text = "protocol version: 3\nsize: 9 bytes\nstate:\n    number: 1\n    default branch: refs/heads/main\n    refs/heads/main: abc\n    something new: x\nThis is a sentence.\n";
        save("0001-records", text, b"ignored");
        save("0002-unreadable", "protocol version: 4\n", &[4, 0xff]);
        let peer = OnionAddress::from_public_key([1; 32]);
        let url = RepoUrl {
            repo: RepoId::parse(&"ab".repeat(32)).unwrap(),
            peers: vec![peer],
        };
        let found = identifiers(&url, dir.path()).unwrap();
        let expected = [
            (peer.to_string(), "peer in the URL"),
            ("04ff".to_owned(), "all of 0002-unreadable"),
            ("abc".to_owned(), "refs/heads/main in 0001-records"),
            ("x".to_owned(), "something new in 0001-records"),
        ]
        .map(|(value, place)| (value, BTreeSet::from([place.to_owned()])));
        assert_eq!(found, Identifiers::from(expected));
        // An address in both URLs is enough.
        let other = Identifiers::from([(peer.to_string(), BTreeSet::new())]);
        assert_eq!(in_both(&found, &other).len(), 1);
    }
}
