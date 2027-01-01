//! Runs the test peer among nodes with real daemons, the real `git` and no Tor.

mod common;
#[path = "common/slow.rs"]
mod slow;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::{MADE_UP, Network, Node, assert_times_are_hidden, git_objects, url};
use gittorrent_core::identity::LockedIdentity;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::loopback::Loopback;
use gittorrent_net::swarm::Waits;
use gittorrent_testpeer::compare::{self, compare};
use gittorrent_testpeer::misbehaviour::Misbehaviour;
use gittorrent_testpeer::{Options, run};
use slow::Peer;
use tempfile::TempDir;
use tokio::runtime::Runtime;

/// The same as those of the nodes. On a busy computer, an answer can take a while, and a
/// second attempt would add messages that these tests don't expect.
const WAITS: Waits = Waits {
    retry: Duration::from_millis(1500),
    pause: Duration::from_millis(20),
    slow: Duration::from_secs(1),
    stall: Duration::from_secs(3),
    give_up: Duration::from_secs(6),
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

/// Runs until it is dropped.
struct TestPeer {
    output: Output,
    dir: TempDir,
    _runtime: Runtime,
}

impl TestPeer {
    /// Joins the repo at `url`, and may contact only `nodes`.
    fn join(
        network: &Network,
        nodes: &[&Node],
        url: &str,
        misbehaviour: Option<Misbehaviour>,
    ) -> Result<Self, String> {
        let dir = tempfile::tempdir().unwrap();
        let output = Output::default();
        let transport = Loopback {
            network: network.dir.path().to_owned(),
            node: dir.path().to_owned(),
        };
        let options = Options {
            url: RepoUrl::parse(url).unwrap(),
            misbehaviour,
            nodes: nodes.iter().map(|node| node.data_dir()).collect(),
            messages: dir.path().join("messages"),
        };
        let runtime = Runtime::new().unwrap();
        let running = runtime.spawn(run(transport, WAITS, options, output.clone()));
        let peer = Self {
            output,
            dir,
            _runtime: runtime,
        };
        while !peer.output().contains("\nURL: ") {
            if running.is_finished() {
                let Err(error) = peer._runtime.block_on(running).unwrap();
                return Err(error);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(peer)
    }

    fn output(&self) -> String {
        String::from_utf8(self.output.0.lock().unwrap().clone()).unwrap()
    }

    /// Everything that it saved, sorted by name.
    fn files(&self) -> Vec<PathBuf> {
        let files = fs::read_dir(self.dir.path().join("messages/1")).unwrap();
        let mut files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
        files.sort();
        files
    }

    /// The names of the messages that it saved, and their exact bytes.
    fn messages(&self) -> Vec<(String, Vec<u8>)> {
        let mut files = self.files();
        files.retain(|file| file.extension().unwrap() == "bin");
        let read = |file: &PathBuf| {
            let name = file.file_stem().unwrap().to_str().unwrap();
            // Without the number.
            (name[5..].to_owned(), fs::read(file).unwrap())
        };
        files.iter().map(read).collect()
    }
}

fn try_clone(node: &Node, url: &str, folder: &str) -> (bool, String) {
    let (ok, _, error) = node.try_git(node.home.path(), &["clone", url, folder]);
    (ok, error)
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    let (ok, error) = try_clone(node, url, folder);
    assert!(ok, "{error}");
    node.home.path().join(folder)
}

/// A repo whose pack has three chunks.
fn large_repo(node: &Node, name: &str) -> PathBuf {
    repo_with_noise(node, name, 700_000)
}

/// A repo with a file of this size that doesn't compress.
fn repo_with_noise(node: &Node, name: &str, size: usize) -> PathBuf {
    let dir = node.repo(name);
    let mut number = 1u64;
    let noise = std::iter::repeat_with(|| {
        number = number
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        number.to_be_bytes()[0]
    });
    fs::write(dir.join("noise"), noise.take(size).collect::<Vec<_>>()).unwrap();
    node.git(&dir, &["add", "."]);
    node.git(&dir, &["commit", "--message=noise"]);
    dir
}

fn names(messages: &[(String, Vec<u8>)]) -> Vec<&str> {
    messages.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn it_joins_a_repo_and_shows_everything_that_it_receives() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = large_repo(&alice, "repo");
    let shared = alice.share(&repo, &[]);
    let peer = TestPeer::join(&network, &[&alice], url(&shared), None).unwrap();
    let received = ["records", "peers", "manifest", "chunk", "chunk", "chunk"];
    assert_eq!(names(&peer.messages()), received);

    // Now only the test peer has the repo.
    alice.stop_daemon();
    let copy = clone(&bob, url(&peer.output()), "copy");
    let head = |node: &Node, dir: &Path| node.git(dir, &["rev-parse", "HEAD", "v1"]);
    assert_eq!(head(&bob, &copy), head(&alice, &repo));
    bob.git(&copy, &["fsck", "--strict"]);

    let messages = peer.messages();
    let requests = [
        "request-for-records",
        "request-for-peers",
        "request-for-manifest",
        "request-for-chunk",
        "request-for-chunk",
        "request-for-chunk",
        "request-for-patches",
    ];
    assert_eq!(names(&messages[received.len()..]), requests);

    // What it prints is what it saves, and can be searched.
    let output = peer.output();
    let mut texts = peer.files();
    texts.retain(|file| file.extension().unwrap() == "txt");
    assert_eq!(texts.len(), messages.len());
    for file in &texts {
        let name = file.file_stem().unwrap().to_str().unwrap();
        let text = fs::read_to_string(file).unwrap();
        let text = text.trim_end().replace('\n', "\n    ");
        let printed = format!("Received {name}:\n    {text}\n");
        assert!(output.contains(&printed), "{printed}{output}");
    }
    let hash = alice.git(&repo, &["rev-parse", "main"]);
    let records = fs::read_to_string(&texts[0]).unwrap();
    let line = format!("refs/heads/main: {}\n", hash.trim());
    assert!(records.contains(&line), "{records}");
}

/// What a node sends to the test peer while it clones this repo.
fn requests(peer: &TestPeer, node: &Node, folder: &str) -> Vec<(String, Vec<u8>)> {
    let before = peer.messages().len();
    clone(node, url(&peer.output()), folder);
    peer.messages().split_off(before)
}

/// Shares a repo with a commit from before `init` and one that was pushed after it.
/// Returns its URL.
fn share_and_push(node: &Node) -> String {
    let repo = node.home.path().join("repo");
    fs::create_dir(&repo).unwrap();
    node.git(&repo, &["init", "--quiet"]);
    let commit = ["commit", "--quiet", "--allow-empty", "--message=new"];
    let mut first = node.command("git", &repo);
    assert!(first.args(commit).envs(MADE_UP).status().unwrap().success());
    let url = url(&node.share(&repo, &[])).to_owned();
    node.git(&repo, &commit);
    node.git(&repo, &["push", "--quiet", "origin", "main"]);
    url
}

#[test]
fn what_nodes_send_says_nothing_about_them() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let mut messages = Vec::new();
    // Each of them answers the test peer, and asks it for the other's repo.
    for (from, to) in [(&alice, &bob), (&bob, &alice)] {
        let shared = share_and_push(from);
        let join = || TestPeer::join(&network, &[from], &shared, None).unwrap();
        let peer = join();
        let answers = peer.messages();
        let asked = requests(&peer, to, "copy");
        assert!(!answers.is_empty() && !asked.is_empty());

        // A later time and another node make no difference to a single byte, so
        // nothing in the messages can depend on them.
        thread::sleep(Duration::from_millis(1100));
        assert_eq!(join().messages(), answers);
        let carol = Node::without_identity(&network);
        assert_eq!(requests(&peer, &carol, "copy"), asked);
        messages.extend(answers);
        messages.extend(asked);
    }

    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let mut secrets = vec![
        hostname.trim().to_owned(),
        std::env::var("USER").unwrap_or_default(),
        env!("CARGO_PKG_VERSION").to_owned(),
        "Linux".to_owned(),
        "linux".to_owned(),
        "test@example.com".to_owned(),
    ];
    secrets.extend([&alice, &bob].map(|node| node.home.path().display().to_string()));
    // Shorter ones could be there by chance.
    secrets.retain(|secret| secret.len() > 3);

    let chunks = messages.iter().filter(|(name, _)| name == "chunk");
    let objects = git_objects(chunks.map(|(_, message)| &message[..]));
    let text = String::from_utf8_lossy(&objects);
    for node in [&alice, &bob] {
        let author = format!("author alice <{}@gittorrent.invalid> ", node.fingerprint());
        assert!(text.contains(&author), "{text}");
    }
    assert_times_are_hidden(&text);
    messages.push(("git objects".to_owned(), objects));
    for (name, message) in &messages {
        for secret in &secrets {
            let mut parts = message.windows(secret.len());
            assert!(
                !parts.any(|part| part == secret.as_bytes()),
                "{name}: {secret}"
            );
        }
    }
}

#[test]
fn a_node_that_seeds_a_repo_doesnt_say_whose_it_is() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    bob.create_identity_as("Bob-the-Reader");
    bob.unlock();
    let shared = share_and_push(&alice);
    clone(&bob, &shared, "copy");
    // The identity is in use on this node.
    let own = bob.share(&bob.repo("own"), &[]);
    let status = bob.status(&[]);
    let urls = status
        .lines()
        .filter_map(|line| line.strip_prefix("  URL: "));
    let seeded = urls.filter(|&seeded| seeded != url(&own));
    let [seeded] = seeded.collect::<Vec<_>>()[..] else {
        panic!("{status}")
    };

    // It gets everything from bob, since nobody else is there.
    alice.stop_daemon();
    let peer = TestPeer::join(&network, &[&bob], seeded, None).unwrap();
    let mut messages = peer.messages();
    let received = ["records", "peers", "manifest", "manifest", "chunk", "chunk"];
    assert_eq!(names(&messages), received);
    let chunks = messages.iter().filter(|(name, _)| name == "chunk");
    let objects = git_objects(chunks.map(|(_, message)| &message[..]));
    messages.push(("git objects".to_owned(), objects));
    for file in peer.files() {
        messages.push((file.display().to_string(), fs::read(file).unwrap()));
    }

    let has = |secret: &[u8]| {
        let mut parts = messages.iter().flat_map(|(_, m)| m.windows(secret.len()));
        parts.any(|part| part == secret)
    };
    // Records contain keys as bytes instead of text.
    let key = |node: &Node| {
        let identity = LockedIdentity::load(&node.data_dir()).unwrap().unwrap();
        postcard::to_allocvec(&identity.profile().key).unwrap()
    };
    // The founder's are there, so this would find them.
    assert!(has(alice.fingerprint().as_bytes()) && has(&key(&alice)));
    assert!(!has(b"Bob-the-Reader"));
    assert!(!has(bob.fingerprint().as_bytes()) && !has(&key(&bob)));
}

/// Shares a repo that no other test repo has anything in common with.
fn share_unique(node: &Node, name: &str) -> String {
    let repo = node.home.path().join(name);
    fs::create_dir(&repo).unwrap();
    node.git(&repo, &["init", "--quiet"]);
    let content = format!("{name} {}", node.home.path().display());
    fs::write(repo.join("file"), content).unwrap();
    node.git(&repo, &["add", "."]);
    node.git(&repo, &["commit", "--quiet", "--message=first"]);
    url(&node.share(&repo, &[])).to_owned()
}

/// The URL that `gittorrent status` shows for the repo that is also at `url`.
fn url_on(node: &Node, url: &str) -> String {
    let (id, _) = url.split_once('?').unwrap();
    let status = node.status(&[]);
    let mut urls = status.lines().filter_map(|l| l.strip_prefix("  URL: "));
    let found = urls.find(|found| found.starts_with(id));
    found.expect(&status).to_owned()
}

/// Returns the result, and what was printed. The messages are saved in `dir`.
fn compare_repos(
    network: &Network,
    nodes: &[&Node],
    urls: [&str; 2],
    dir: &Path,
) -> (Result<(), String>, String) {
    let output = Output::default();
    let transport = Loopback {
        network: network.dir.path().to_owned(),
        node: dir.to_owned(),
    };
    let options = compare::Options {
        urls: urls.map(|url| RepoUrl::parse(url).unwrap()),
        nodes: nodes.iter().map(|node| node.data_dir()).collect(),
        messages: dir.to_owned(),
    };
    let outputs = [output.clone(), output.clone()];
    let comparing = compare(transport, WAITS, options, outputs);
    let result = Runtime::new().unwrap().block_on(comparing);
    let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    (result, output)
}

#[test]
fn repos_that_one_node_seeds_cant_be_linked() {
    let network = Network::new();
    let (alice, bob, carol) = (
        Node::new(&network),
        Node::new(&network),
        Node::new(&network),
    );
    let nodes = [&alice, &bob, &carol];
    let from_alice = share_unique(&alice, "one");
    let from_carol = share_unique(&carol, "two");
    clone(&bob, &from_alice, "one");
    clone(&bob, &from_carol, "two");
    let seeded = [&from_alice, &from_carol].map(|url| url_on(&bob, url));
    let seeded = seeded.each_ref().map(String::as_str);
    let dir = tempfile::tempdir().unwrap();
    // The founders aren't needed for it, and don't have to run.
    alice.stop_daemon();
    let (result, output) = compare_repos(&network, &nodes, seeded, dir.path());
    assert_eq!(result, Ok(()), "{output}");
    assert!(output.ends_with("\nNone of them is in both.\n"), "{output}");
    let refused = output.matches("It says that it doesn't have that one, and names nobody");
    assert_eq!(refused.count(), 2, "{output}");

    // This finds something if it is there: one founder signs both of these.
    let more = share_unique(&carol, "three");
    let (result, output) = compare_repos(&network, &nodes, [&from_carol, &more], dir.path());
    assert!(result.unwrap_err().contains("can link these repos"));
    let found = format!("Found in both: {}\n", carol.fingerprint());
    assert!(output.contains(&found), "{output}");
    assert_eq!(output.matches("Found in both: ").count(), 1, "{output}");

    // These would show nothing, so they aren't compared.
    for (urls, reason) in [
        ([seeded[0], &from_carol], "from different nodes"),
        ([seeded[0], seeded[0]], "for the same repo"),
        ([&from_alice, &from_carol], "refusing to contact"),
    ] {
        let (result, output) = compare_repos(&network, &nodes, urls, dir.path());
        let error = result.unwrap_err();
        assert!(error.contains(reason), "{error}");
        assert_eq!(output, "");
    }
}

#[test]
fn no_message_contains_both_an_address_and_an_identity() {
    let network = Network::new();
    let (alice, bob, mut carol) = (
        Node::new(&network),
        Node::new(&network),
        Node::without_identity(&network),
    );
    carol.sync = Some(300);
    let shared = share_and_push(&alice);
    clone(&bob, &shared, "copy");
    let own = url(&bob.share(&large_repo(&bob, "own"), &[])).to_owned();
    let seeded = url_on(&bob, &shared);

    let mut messages = Vec::new();
    let mut urls = vec![shared, own.clone(), seeded.clone()];
    for url in [&own, &seeded] {
        let peer = TestPeer::join(&network, &[&bob], url, None).unwrap();
        // Bob's node answers the test peer. Carol's asks it, first for a clone and
        // then for new states.
        let folder = format!("copy{}", urls.len());
        clone(&carol, common::url(&peer.output()), &folder);
        let requests = |peer: &TestPeer| {
            let messages = peer.messages();
            let requests = messages.iter().filter(|(n, _)| n == "request-for-records");
            requests.count()
        };
        let start = Instant::now();
        while requests(&peer) < 3 {
            assert!(start.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(20));
        }
        urls.push(common::url(&peer.output()).to_owned());
        for file in peer.files() {
            messages.push((file.display().to_string(), fs::read(file).unwrap()));
        }
        let saved = peer.messages();
        let chunks = saved.iter().filter(|(name, _)| name == "chunk");
        // A large pack has several chunks, which can't be unpacked one by one.
        if url == &seeded {
            let objects = git_objects(chunks.map(|(_, message)| &message[..]));
            messages.push(("git objects".to_owned(), objects));
        }
    }

    // As text, and as the bytes that messages contain.
    let mut addresses = Vec::new();
    for url in &urls {
        let address = RepoUrl::parse(url).unwrap().peers[0];
        addresses.push(address.to_string().into_bytes());
        addresses.push(postcard::to_allocvec(&address).unwrap());
    }
    let mut identities = Vec::new();
    for node in [&alice, &bob] {
        let identity = LockedIdentity::load(&node.data_dir()).unwrap().unwrap();
        identities.push(node.fingerprint().into_bytes());
        identities.push(postcard::to_allocvec(&identity.profile().key).unwrap());
    }
    let has = |message: &[u8], secrets: &[Vec<u8>]| {
        let is_in = |secret: &Vec<u8>| message.windows(secret.len()).any(|part| part == secret);
        secrets.iter().any(is_in)
    };
    let mut with_identity = 0;
    for (name, message) in &messages {
        if has(message, &identities) {
            assert!(!has(message, &addresses), "{name}");
            with_identity += 1;
        }
    }
    // Both forms of the records of both repos, and the commits.
    assert_eq!(with_identity, 5);
}

#[test]
fn a_clone_is_refused_whatever_it_changes() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let shared = alice.share(&large_repo(&alice, "repo"), &[]);
    let cases = [
        (
            Misbehaviour::ChangedGenesis,
            "Sending a changed genesis record: the founder is ",
            "the genesis record doesn't match the repo ID",
        ),
        (
            Misbehaviour::ChangedMembership,
            "Sending a changed membership record: ",
            "the membership record isn't a valid one signed by the repo's founder",
        ),
        (
            Misbehaviour::ChangedState,
            "Sending a changed state: refs/heads/main is at ",
            "the state isn't a valid one signed by a maintainer of the repo",
        ),
        (
            Misbehaviour::ChangedManifest,
            "Sending a changed manifest: the hash of chunk 3 is ",
            "a manifest doesn't match the repo's state",
        ),
        (
            Misbehaviour::ChangedChunk,
            "Sending a changed chunk: the last byte of chunk 3 of 3 is ",
            "a chunk doesn't match its manifest",
        ),
    ];
    for (misbehaviour, sent, reason) in cases {
        let peer = TestPeer::join(&network, &[&alice], url(&shared), Some(misbehaviour)).unwrap();
        assert!(!peer.output().contains("Sending"), "{}", peer.output());
        let start = Instant::now();
        let (ok, error) = try_clone(&bob, url(&peer.output()), "copy");
        assert!(!ok, "{misbehaviour:?}");
        let reason = format!("error: couldn't get this repo from a peer: {reason}");
        assert!(error.contains(&reason), "{misbehaviour:?}: {error}");
        assert!(!bob.home.path().join("copy").exists(), "{misbehaviour:?}");
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(peer.output().contains(sent), "{}", peer.output());
    }
}

/// How nodes deal with what US-11 is about: what the test peer does, what it prints, and
/// why others drop it.
const BAD_DATA: [(Misbehaviour, &str, &str); 3] = [
    (
        Misbehaviour::CorruptedChunks,
        "Sending a corrupted chunk: its first byte is changed\n",
        "a chunk doesn't match its manifest",
    ),
    (
        Misbehaviour::OversizedManifest,
        "Sending the length of an oversized manifest: 32 MiB\n",
        "it offered a manifest over the limit of 16 MiB, which was refused",
    ),
    (
        Misbehaviour::OversizedChunk,
        "Sending the length of an oversized chunk: 512 KiB\n",
        "it offered a chunk over the limit of 256 KiB, which was refused",
    ),
];

/// Checks that whoever was offered something oversized downloaded none of it.
fn assert_nothing_was_downloaded(peer: &TestPeer, misbehaviour: Misbehaviour) {
    let size = match misbehaviour {
        Misbehaviour::OversizedManifest => 32 * 1024 * 1024,
        Misbehaviour::OversizedChunk => 512 * 1024,
        _ => return,
    };
    let refused = format!(
        "Refused: the other node closed the connection after it got the length. It downloaded 0 of the {size} bytes."
    );
    let start = Instant::now();
    // It finds out a moment after the other node has gone on.
    while !peer.output().contains(&refused) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}",
            peer.output()
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!peer.output().contains("NOT refused"), "{}", peer.output());
}

#[test]
fn a_clone_gets_what_a_bad_peer_corrupts_from_an_honest_one() {
    let network = Network::new();
    let alice = Node::new(&network);
    // Its 10 chunks take the honest peer long enough that the bad one is asked too.
    let repo = repo_with_noise(&alice, "repo", 2_500_000);
    let shared = RepoUrl::parse(url(&alice.share(&repo, &[]))).unwrap();
    let official = alice.git(&repo, &["log", "--format=%H", "main", "v1"]);
    let bad_peers = BAD_DATA.map(|(misbehaviour, ..)| {
        let url = shared.to_string();
        TestPeer::join(&network, &[&alice], &url, Some(misbehaviour)).unwrap()
    });
    alice.stop_daemon();
    let honest = Peer::new(&network, "honest", &alice, shared.repo);

    for ((misbehaviour, sent, reason), bad) in BAD_DATA.into_iter().zip(&bad_peers) {
        let bob = Node::without_identity(&network);
        let from_bad = RepoUrl::parse(url(&bad.output())).unwrap().peers[0];
        let both = RepoUrl {
            repo: shared.repo,
            peers: vec![from_bad, honest.address],
        };
        let (ok, shown) = try_clone(&bob, &both.to_string(), "copy");
        assert!(ok, "{misbehaviour:?}: {shown}");
        assert!(bad.output().contains(sent), "{}", bad.output());
        // Nothing that came from the bad one was used.
        assert!(shown.contains(" MB from 1 peer."), "{shown}");
        let copy = bob.home.path().join("copy");
        let log = bob.git(&copy, &["log", "--format=%H", "main", "v1"]);
        assert_eq!(log, official);
        let check = ["fsck", "--full", "--strict"];
        let (ok, output, error) = bob.try_git(&copy, &check);
        assert!(ok && output.is_empty() && error.is_empty(), "{error}");
        assert!(fs::read(copy.join("noise")).unwrap() == fs::read(repo.join("noise")).unwrap());

        let status = bob.status(&[]);
        let dropped = format!("dropped the peer {from_bad}: {reason}\n");
        assert_eq!(status.matches(&dropped).count(), 1, "{status}");
        assert_eq!(status.matches("dropped the peer").count(), 1, "{status}");
        assert_nothing_was_downloaded(bad, misbehaviour);
    }
}

#[test]
fn nothing_is_kept_of_what_only_a_bad_peer_sends() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = alice.share(&large_repo(&alice, "repo"), &[]);
    for (misbehaviour, sent, reason) in BAD_DATA {
        let peer = TestPeer::join(&network, &[&alice], url(&shared), Some(misbehaviour)).unwrap();
        let output = peer.output();
        let (ok, error) = try_clone(&bob, url(&output), "copy");
        assert!(!ok, "{misbehaviour:?}");
        let expected = format!("error: couldn't get this repo from a peer: {reason}\n");
        assert!(error.contains(&expected), "{misbehaviour:?}: {error}");
        assert!(peer.output().contains(sent), "{}", peer.output());
        assert!(!bob.home.path().join("copy").exists());
        assert_eq!(bob.stored_repos(), 0);
        let (_, address) = url(&output).split_once("?peer=").unwrap();
        let dropped = format!("dropped the peer {address}: {reason}\n");
        let status = bob.status(&[]);
        assert!(status.contains(&dropped), "{status}");
        assert_nothing_was_downloaded(&peer, misbehaviour);
    }
}

#[test]
fn others_hear_nothing_of_a_rejected_push() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let peer = TestPeer::join(&network, &[&alice], url(&shared), None).unwrap();
    let output = peer.output();
    let (_, address) = url(&output).split_once("?peer=").unwrap();
    // Alice's node gives a push to everyone in the URL that it is for.
    let both = format!("{}&peer={address}", url(&shared));
    alice.git(&repo, &["remote", "set-url", "origin", &both]);

    let before = peer.messages();
    let commit = ["commit", "--quiet", "--allow-empty", "--message=new"];
    let mut revealing = alice.command("git", &repo);
    revealing.args(commit).env("GIT_AUTHOR_NAME", "Real Name");
    assert!(revealing.status().unwrap().success());
    let (ok, _, error) = alice.try_git(&repo, &["push", "origin", "main"]);
    assert!(!ok);
    assert!(
        error.contains("another name or email: Real Name <"),
        "{error}"
    );
    // On a busy computer, an answer from when it joined can still arrive.
    let new = peer.messages().split_off(before.len());
    let is_about_push = |name: &&str| *name == "offer" || name.starts_with("request-");
    assert!(!names(&new).iter().any(is_about_push), "{:?}", names(&new));

    // Otherwise it does hear of it.
    alice.git(&repo, &["reset", "--quiet", "--hard", "HEAD~"]);
    alice.git(&repo, &commit);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    let new = peer.messages().split_off(before.len());
    assert!(names(&new).contains(&"offer"), "{:?}", names(&new));
}

#[test]
fn others_hear_nothing_of_a_rejected_patch() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let copy = clone(&bob, url(&shared), "copy");
    let peer = TestPeer::join(&network, &[&alice, &bob], url(&shared), None).unwrap();
    let output = peer.output();
    let (_, address) = url(&output).split_once("?peer=").unwrap();
    let both = format!("{}&peer={address}", url(&shared));
    bob.git(&copy, &["remote", "set-url", "origin", &both]);
    let count = peer.messages().len();

    let submit = ["push", "origin", "HEAD:refs/patches/new"];
    let commit = ["commit", "--quiet", "--allow-empty", "--message=new"];
    bob.git(&copy, &commit);
    let without_identity = bob.try_git(&copy, &submit);
    bob.create_identity_as("Bob");
    bob.unlock();
    let by_another = bob.try_git(&copy, &submit);
    for ((ok, _, error), reason) in [
        (without_identity, "run: gittorrent identity create"),
        (by_another, "another name or email: anonymous <"),
    ] {
        assert!(!ok && error.contains(reason), "{error}");
    }
    // On a busy computer, an answer from when it joined can still arrive.
    let new = peer.messages().split_off(count);
    let is_about_patch = |name: &&str| *name == "offer" || name.contains("patch");
    assert!(!names(&new).iter().any(is_about_patch), "{:?}", names(&new));

    // Otherwise it does hear of it, and of nothing else that is new.
    bob.git(&copy, &["reset", "--quiet", "--hard", "HEAD~"]);
    bob.git(&copy, &commit);
    let (ok, _, error) = bob.try_git(&copy, &submit);
    assert!(ok, "{error}");
    let (_, id) = error.split_once("Submitted the patch ").unwrap();
    let id = id.split('.').next().unwrap();
    let start = Instant::now();
    let offer = format!("patch: {id}");
    while !peer.output().contains(&offer) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}",
            peer.output()
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!peer.output().contains("number: 2"), "{}", peer.output());
}

#[test]
fn a_bad_patch_is_never_stored_and_status_shows_why() {
    let network = Network::new();
    let alice = Node::new(&network);
    let shared = alice.share(&alice.repo("repo"), &[]);
    for (misbehaviour, sent, reason) in [
        (
            Misbehaviour::ChangedPatch,
            "Sending a changed patch: the title of ",
            "it sent a patch that isn't a valid one for this repo, or that was changed after its author signed it",
        ),
        (
            Misbehaviour::RevealingPatch,
            "Sending a patch with a revealing commit: ",
            "it sent a patch that shows more than its author's GitTorrent name: the commit ",
        ),
    ] {
        let peer = TestPeer::join(&network, &[&alice], url(&shared), Some(misbehaviour)).unwrap();
        let output = peer.output();
        let (_, address) = url(&output).split_once("?peer=").unwrap();
        let mut bob = Node::without_identity(&network);
        // The rest of the repo is genuine, so bob gets it.
        let copy = clone(&bob, url(&output), "copy");
        assert!(peer.output().contains(sent), "{}", peer.output());
        let dropped = format!("dropped the peer {address}: {reason}");
        let assert_refused = |status: &str| {
            assert_eq!(status.matches(&dropped).count(), 1, "{status}");
            assert_eq!(field(status, "Stored patches"), "0", "{status}");
            assert!(field(status, "Official state").starts_with("number 1, "));
        };
        let status = bob.status(&[]);
        assert_refused(&status);
        if misbehaviour == Misbehaviour::RevealingPatch {
            let details = "(Improve it) has another name or email, an exact time, a timezone";
            assert!(status.contains(details), "{status}");
            // Bob needn't see whose name it is.
            assert!(!status.contains("Real Name"), "{status}");
        }
        assert_eq!(patch_files(&bob), 0);

        // A sync finds it too.
        bob.stop_daemon();
        bob.sync = Some(300);
        bob.git(&copy, &["fetch", "--quiet", url(&output)]);
        wait_for_sync(&bob);
        assert_refused(&bob.status(&[]));
        assert_eq!(patch_files(&bob), 0);
    }

    // The same check lets a good one through.
    let bob = Node::without_identity(&network);
    bob.create_identity_as("Bob");
    bob.unlock();
    let copy = clone(&bob, url(&shared), "copy");
    bob.git(
        &copy,
        &["commit", "--quiet", "--allow-empty", "--message=new"],
    );
    bob.git(
        &copy,
        &["push", "--quiet", "origin", "HEAD:refs/patches/new"],
    );
    assert_eq!(field(&alice.status(&[]), "Stored patches"), "1");
    assert_eq!(patch_files(&alice), 3);
}

/// How many files a node has for the patches of its only repo.
fn patch_files(node: &Node) -> usize {
    let mut repos = fs::read_dir(node.data_dir().join("repos")).unwrap();
    let repo = repos.next().unwrap().unwrap().path();
    let files = fs::read_dir(repo.join("patches"));
    files.map_or(0, Iterator::count)
}

#[test]
fn a_sync_never_stores_corrupted_chunks() {
    let network = Network::new();
    let (alice, mut bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let copy = clone(&bob, url(&shared), "copy");
    let before = field(&bob.status(&[]), "Official state").to_owned();
    assert!(before.starts_with("number 1, "), "{before}");
    bob.stop_daemon();
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    // It has the genuine new state, but corrupts what is in it.
    let misbehaviour = Some(Misbehaviour::CorruptedChunks);
    let peer = TestPeer::join(&network, &[&alice], url(&shared), misbehaviour).unwrap();
    let output = peer.output();
    alice.stop_daemon();

    // Bob's node hears of it only now, and nobody else is there.
    let (ok, _, error) = bob.try_git(&copy, &["fetch", url(&output), "main"]);
    assert!(!ok);
    let reason = "a chunk doesn't match its manifest";
    assert!(error.contains(reason), "{error}");
    let (_, address) = url(&output).split_once("?peer=").unwrap();
    let status = bob.status(&[]);
    assert!(
        status.contains(&format!("dropped the peer {address}: {reason}")),
        "{status}"
    );
    assert_eq!(field(&status, "Official state"), before);

    // Once alice is back, a sync gets the genuine ones.
    bob.stop_daemon();
    bob.sync = Some(300);
    alice.git(&repo, &["ls-remote", "origin"]);
    bob.git(&copy, &["ls-remote", "origin"]);
    let start = Instant::now();
    while !field(&bob.status(&[]), "Official state").starts_with("number 2, ") {
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(20));
    }
    bob.git(&copy, &["fetch", "--quiet"]);
    let new = bob.git(&copy, &["rev-parse", "origin/main"]);
    assert_eq!(new, alice.git(&repo, &["rev-parse", "main"]));
}

#[test]
fn an_ip_address_is_never_taken_for_a_peer() {
    let network = Network::new();
    let (alice, mut bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let misbehaviour = Some(Misbehaviour::IpAddressPeer);
    let peer = TestPeer::join(&network, &[&alice], url(&shared), misbehaviour).unwrap();
    let from_peer = peer.output();
    let from_peer = url(&from_peer);
    let (_, address) = from_peer.split_once("?peer=").unwrap();
    bob.sync = Some(300);

    // The repo itself is genuine, so bob gets it.
    let copy = clone(&bob, from_peer, "copy");
    bob.git(&copy, &["fsck", "--strict"]);
    let sent = "Sending a list of peers with the IP address 192.0.2.1:9418 in it";
    assert!(peer.output().contains(sent), "{}", peer.output());
    wait_for_sync(&bob);
    let status = bob.status(&["--verbose"]);
    assert!(status.contains(address), "{status}");
    assert!(!status.contains("192.0.2.1"), "{status}");
    let reason = format!(
        "dropped the peer {address}: it sent an address of another peer that isn't an onion address"
    );
    assert!(status.contains(&reason), "{status}");
    let mut files = vec![bob.data_dir()];
    while let Some(path) = files.pop() {
        if path.is_dir() {
            let entries = fs::read_dir(&path).unwrap();
            files.extend(entries.map(|entry| entry.unwrap().path()));
        } else if path.is_file() {
            let content = fs::read(&path).unwrap();
            let mut parts = content.windows(9);
            assert!(!parts.any(|part| part == b"192.0.2.1"), "{path:?}");
        }
    }
}

#[test]
fn the_peers_of_one_repo_arent_named_at_the_address_of_another() {
    let network = Network::new();
    let (mut alice, mut bob) = (Node::new(&network), Node::without_identity(&network));
    let urls = ["one", "two"].map(|name| share_unique(&alice, name));
    alice.stop_daemon();
    // Now they tell each other about new repos.
    alice.sync = Some(1_000_000);
    bob.sync = Some(1_000_000);
    alice.git(&alice.home.path().join("one"), &["ls-remote", "origin"]);
    for (url, name) in urls.iter().zip(["one", "two"]) {
        clone(&bob, url, name);
    }
    let addresses = urls.each_ref().map(|url| {
        let own = url_on(&bob, url);
        own.split_once("?peer=").unwrap().1.to_owned()
    });
    let start = Instant::now();
    loop {
        let status = alice.status(&["--verbose"]);
        if addresses.iter().all(|address| status.contains(address)) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        thread::sleep(Duration::from_millis(20));
    }

    let dir = tempfile::tempdir().unwrap();
    let compared = urls.each_ref().map(String::as_str);
    let (_, output) = compare_repos(&network, &[&alice, &bob], compared, dir.path());
    // Each address names bob's for its own repo, and nobody for the other one.
    for address in &addresses {
        let line = format!("peer: {address}");
        assert_eq!(output.matches(&line).count(), 1, "{output}");
    }
    let refused = output.matches("It says that it doesn't have that one, and names nobody");
    assert_eq!(refused.count(), 2, "{output}");
    // Alice founded both, but nothing else links them.
    let founder = format!("Found in both: {}\n", alice.fingerprint());
    assert!(output.contains(&founder), "{output}");
    assert_eq!(output.matches("Found in both: ").count(), 1, "{output}");
}

#[test]
fn status_shows_that_a_state_was_rejected_and_why() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let shared = alice.share(&alice.repo("repo"), &[]);
    let misbehaviour = Some(Misbehaviour::ChangedState);
    let peer = TestPeer::join(&network, &[&alice], url(&shared), misbehaviour).unwrap();
    let from_peer = peer.output();
    let (_, address) = url(&from_peer).split_once("?peer=").unwrap();

    // The repo is already known, and its state must not change.
    clone(&bob, url(&shared), "copy");
    let official = |status: &str| {
        let line = status.lines().find(|line| line.contains("Official state:"));
        line.expect(status).to_owned()
    };
    let before = official(&bob.status(&[]));
    assert!(before.contains("number 1, signed by "), "{before}");
    // Otherwise, bob would get it from her, since he knows her address.
    alice.stop_daemon();
    let (ok, _) = try_clone(&bob, url(&from_peer), "failed");
    assert!(!ok);

    let status = bob.status(&[]);
    let reason = format!(
        "dropped the peer {address}: the state isn't a valid one signed by a maintainer of the repo"
    );
    let (_, problems) = status.split_once("Recent problems:\n").expect(&status);
    assert!(problems.trim_end().ends_with(&reason), "{status}");
    assert!(problems.contains(" UTC  repo "), "{status}");
    assert_eq!(official(&status), before);
}

#[test]
fn a_forged_or_changed_state_doesnt_change_what_others_list() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let url = url(&shared);
    let copy = clone(&bob, url, "copy");
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    bob.git(&copy, &["fetch", "--quiet"]);
    let list = || bob.git(&copy, &["ls-remote", "origin"]);
    let before = list();
    let head = alice.git(&repo, &["rev-parse", "main"]);
    assert!(before.starts_with(head.trim()), "{before}");
    let official = |status: &str| {
        let line = status.lines().find(|line| line.contains("Official state:"));
        line.expect(status).to_owned()
    };
    let state = official(&bob.status(&[]));
    assert!(state.contains("number 2, signed by "), "{state}");

    for (misbehaviour, sent) in [
        (
            Misbehaviour::ForgedState,
            "Sending a forged state: number 3, where refs/heads/main is at ",
        ),
        (
            Misbehaviour::ChangedState,
            "Sending a changed state: refs/heads/main is at ",
        ),
    ] {
        let peer = TestPeer::join(&network, &[&alice], url, Some(misbehaviour)).unwrap();
        let output = peer.output();
        let (_, address) = common::url(&output).split_once("?peer=").unwrap();
        // Bob asks both the test peer and alice.
        let both = format!("{url}&peer={address}");
        bob.git(&copy, &["remote", "set-url", "origin", &both]);
        assert_eq!(list(), before, "{misbehaviour:?}");
        assert!(peer.output().contains(sent), "{}", peer.output());

        let status = bob.status(&[]);
        let reason = format!(
            "dropped the peer {address}: the state isn't a valid one signed by a maintainer of the repo"
        );
        let (_, problems) = status.split_once("Recent problems:\n").expect(&status);
        assert!(
            problems.lines().next().unwrap().ends_with(&reason),
            "{status}"
        );
        assert_eq!(official(&status), state);

        // Without anyone honest, there is an error instead of a wrong answer.
        alice.stop_daemon();
        let alone = common::url(&output);
        let (ok, listed, error) = bob.try_git(&copy, &["ls-remote", alone]);
        assert!(!ok && listed.is_empty(), "{listed}");
        assert!(error.contains("the state isn't a valid one"), "{error}");
        assert_eq!(official(&bob.status(&[])), state);
        // This starts her daemon again.
        alice.git(&repo, &["ls-remote", "origin"]);
    }
}

/// What follows this in the only repo that `gittorrent status` shows.
fn field<'a>(status: &'a str, name: &str) -> &'a str {
    let mut lines = status.lines().map(str::trim);
    let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    value.expect(status).trim()
}

/// Waits until a node has finished a sync that started after this was called.
fn wait_for_sync(node: &Node) -> String {
    let start = Instant::now();
    // Whole seconds are shown, and the first of these syncs could have begun before.
    let mut seen = Vec::new();
    while seen.len() < 3 {
        assert!(start.elapsed() < Duration::from_secs(20), "{seen:?}");
        thread::sleep(Duration::from_millis(20));
        let status = node.status(&[]);
        let last = field(&status, "Last sync").to_owned();
        if last.starts_with("20") && !seen.contains(&last) {
            seen.push(last);
        }
    }
    node.status(&[])
}

#[test]
fn a_sync_refuses_a_bad_state_and_the_node_keeps_passing_on_the_good_one() {
    let network = Network::new();
    let (alice, mut bob) = (Node::new(&network), Node::without_identity(&network));
    bob.sync = Some(300);
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let url = url(&shared);
    let push = || {
        alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
        alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    };
    push();
    let misbehaviour = Some(Misbehaviour::ForgedState);
    let peer = TestPeer::join(&network, &[&alice], url, misbehaviour).unwrap();
    let output = peer.output();
    let (_, address) = common::url(&output).split_once("?peer=").unwrap();
    // Bob gets the repo from alice, and then asks both of them.
    clone(&bob, &format!("{url}&peer={address}"), "copy");
    let reason = "the state isn't a valid one signed by a maintainer of the repo";
    let dropped = format!("dropped the peer {address}: {reason}");

    let status = wait_for_sync(&bob);
    assert!(!field(&status, "Last sync").contains("failed"), "{status}");
    assert!(status.contains(&dropped), "{status}");
    let state = field(&status, "Official state").to_owned();
    assert!(state.starts_with("number 2, "), "{state}");

    // The forged state isn't newer than this one, but still wrong.
    push();
    let start = Instant::now();
    while !field(&bob.status(&[]), "Official state").starts_with("number 3, ") {
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(20));
    }

    // Now nobody else answers.
    alice.stop_daemon();
    let status = wait_for_sync(&bob);
    let failed = format!("failed: couldn't get this repo from a peer: {reason}");
    assert!(field(&status, "Last sync").ends_with(&failed), "{status}");
    assert!(field(&status, "Official state").starts_with("number 3, "));
    let carol = Node::without_identity(&network);
    let copy = clone(&carol, field(&status, "URL"), "copy");
    let head = |node: &Node, dir: &Path| node.git(dir, &["rev-parse", "HEAD"]);
    assert_eq!(head(&carol, &copy), head(&alice, &repo));
}

const OLD_STATE_SENT: &str = "Sending the state from when this peer started: number 1\n";

/// Alice and bob, who has a clone of her repo and also asks a test peer. That one still has
/// the first state, after she pushed another one. Returns both repos too.
fn with_an_old_peer(network: &Network) -> (Node, PathBuf, Node, PathBuf, TestPeer) {
    let (alice, bob) = (Node::new(network), Node::without_identity(network));
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let copy = clone(&bob, url(&shared), "copy");
    let misbehaviour = Some(Misbehaviour::OldState);
    let peer = TestPeer::join(network, &[&alice], url(&shared), misbehaviour).unwrap();
    let output = peer.output();
    let (_, address) = url(&output).split_once("?peer=").unwrap();
    let both = format!("{}&peer={address}", url(&shared));
    bob.git(&copy, &["remote", "set-url", "origin", &both]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    (alice, repo, bob, copy, peer)
}

/// Everything that a fetch could change for the user.
fn refs_and_files(node: &Node, repo: &Path) -> [String; 3] {
    [
        &["for-each-ref"][..],
        &["status", "--porcelain", "--branch"],
        &["rev-parse", "HEAD"],
    ]
    .map(|args| node.git(repo, args))
}

#[test]
fn a_fetch_gets_the_newest_state_although_a_peer_offers_an_old_one() {
    let network = Network::new();
    let (alice, repo, bob, copy, peer) = with_an_old_peer(&network);
    let newest = alice.git(&repo, &["rev-parse", "main"]);
    assert_ne!(bob.git(&copy, &["rev-parse", "origin/main"]), newest);

    let (ok, _, error) = bob.try_git(&copy, &["fetch"]);
    assert!(ok && !error.contains("warning"), "{error}");
    assert_eq!(bob.git(&copy, &["rev-parse", "origin/main"]), newest);
    let state = |node: &Node| field(&node.status(&[]), "Official state").to_owned();
    assert!(state(&bob).starts_with("number 2, "), "{}", state(&bob));
    // Someone who has never seen the repo gets the newest one too.
    let carol = Node::without_identity(&network);
    let both = bob.git(&copy, &["remote", "get-url", "origin"]);
    let cloned = clone(&carol, both.trim(), "copy");
    assert_eq!(carol.git(&cloned, &["rev-parse", "HEAD"]), newest);
    assert!(state(&carol).starts_with("number 2, "));

    // The others don't wait long for an answer, so it can take a few times.
    let start = Instant::now();
    while !peer.output().contains(OLD_STATE_SENT) {
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(
            bob.git(&copy, &["ls-remote", "origin"])
                .contains(&newest[..40])
        );
    }
    // A peer that is only behind did nothing wrong.
    assert!(!bob.status(&[]).contains("dropped the peer"));
}

#[test]
fn a_fetch_never_goes_back_to_an_old_state() {
    let network = Network::new();
    let (alice, _, bob, copy, peer) = with_an_old_peer(&network);
    bob.git(&copy, &["pull", "--quiet"]);
    alice.stop_daemon();
    let before = refs_and_files(&bob, &copy);
    let alone = url(&peer.output()).to_owned();
    let warning = "warning: everyone who answered has only the older official state number 1, so this computer keeps number 2.";
    // Before and after a restart.
    for _ in 0..2 {
        for args in [&["fetch"][..], &["pull"], &["fetch", &alone, "main"]] {
            let (ok, _, error) = bob.try_git(&copy, args);
            assert!(ok, "{args:?}: {error}");
            assert!(error.contains(warning), "{args:?}: {error}");
            assert!(error.contains("Downloaded nothing"), "{args:?}: {error}");
            assert_eq!(refs_and_files(&bob, &copy), before, "{args:?}");
        }
        let (ok, _, error) = bob.try_git(&copy, &["fetch", "--quiet"]);
        assert!(ok && error.is_empty(), "{error}");
        let status = bob.status(&[]);
        assert!(field(&status, "Official state").starts_with("number 2, "));
        bob.stop_daemon();
    }
    assert!(peer.output().contains(OLD_STATE_SENT), "{}", peer.output());

    // The git repo remembers it too, in case the node's own data is gone.
    fs::remove_dir_all(bob.data_dir().join("repos")).unwrap();
    for args in [&["fetch"][..], &["pull"], &["ls-remote", "origin"]] {
        let (ok, output, error) = bob.try_git(&copy, args);
        assert!(!ok && output.is_empty(), "{args:?}: {output}");
        let reason = "error: this repo already has the official state number 2, but only the older number 1 can be found now.";
        assert!(error.contains(reason), "{args:?}: {error}");
        assert_eq!(refs_and_files(&bob, &copy), before, "{args:?}");
    }
    assert_eq!(bob.stored_repos(), 0);
}

#[test]
fn a_fetch_refuses_an_old_state_if_it_couldnt_download_the_new_one() {
    let network = Network::new();
    let (alice, repo, bob, copy, _peer) = with_an_old_peer(&network);
    let before = refs_and_files(&bob, &copy);
    let packs = fs::read_dir(alice.data_dir().join("repos")).unwrap();
    let packs = packs.map(|repo| repo.unwrap().path().join("packs")).next();
    let packs = packs.unwrap();
    // Bob hears of the new state, but alice goes offline before he has what is in it.
    let hidden = packs.with_file_name("hidden");
    fs::rename(&packs, &hidden).unwrap();
    let (ok, _, _) = bob.try_git(&copy, &["fetch"]);
    assert!(!ok);
    alice.stop_daemon();
    fs::rename(&hidden, &packs).unwrap();

    for _ in 0..2 {
        for args in [&["fetch"][..], &["ls-remote", "origin"]] {
            let (ok, output, error) = bob.try_git(&copy, args);
            assert!(!ok && output.is_empty(), "{args:?}: {output}");
            let reason = "error: everyone who answered has only the older official state number 1, but this computer has already seen number 2.";
            assert!(error.contains(reason), "{args:?}: {error}");
            assert_eq!(refs_and_files(&bob, &copy), before, "{args:?}");
        }
        bob.stop_daemon();
    }

    // This starts her daemon again.
    alice.git(&repo, &["ls-remote", "origin"]);
    bob.git(&copy, &["fetch"]);
    let newest = alice.git(&repo, &["rev-parse", "main"]);
    assert_eq!(bob.git(&copy, &["rev-parse", "origin/main"]), newest);
}

#[test]
fn it_contacts_only_the_nodes_that_it_knows() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let from_alice = alice.share(&alice.repo("one"), &[]);
    let from_bob = bob.share(&bob.repo("two"), &[]);
    let (from_alice, from_bob) = (url(&from_alice), url(&from_bob));
    let (_, stranger) = from_bob.split_once("?peer=").unwrap();
    let refusal = format!("refusing to contact {stranger}");
    let join = |nodes: &[&Node], url: &str| {
        let error = TestPeer::join(&network, nodes, url, None).err().unwrap();
        assert!(error.starts_with(&refusal), "{error}");
    };

    join(&[&alice], from_bob);
    join(&[], from_bob);
    // One that it knows doesn't make up for one that it doesn't.
    join(&[&alice], &format!("{from_alice}&peer={stranger}"));
    // Bob runs, but doesn't share that repo at this address.
    join(&[&alice, &bob], &format!("{from_alice}&peer={stranger}"));

    // It can't tell that a stopped node is one of them, and doesn't start it.
    bob.stop_daemon();
    join(&[&alice, &bob], from_bob);
    assert!(bob.daemons().is_empty());
}
