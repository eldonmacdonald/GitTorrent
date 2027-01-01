//! The test peer, among nodes that connect to each other without Tor.
#![allow(dead_code, reason = "each test program uses only some of this")]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use gittorrent_core::url::RepoUrl;
use gittorrent_net::loopback::Loopback;
use gittorrent_net::swarm::Waits;
use gittorrent_testpeer::ask::ask;
use gittorrent_testpeer::misbehaviour::Misbehaviour;
use gittorrent_testpeer::{Options, run};
use tempfile::TempDir;
use tokio::runtime::Runtime;

use crate::common::{Network, Node};

/// The same as those of the nodes. On a busy computer, an answer can take a while, and a
/// second attempt would add messages that these tests don't expect.
pub const WAITS: Waits = Waits {
    retry: Duration::from_millis(1500),
    pause: Duration::from_millis(20),
    slow: Duration::from_secs(1),
    stall: Duration::from_secs(3),
    give_up: Duration::from_secs(6),
};

#[derive(Clone, Default)]
pub struct Output(Arc<Mutex<Vec<u8>>>);

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Runs until it is dropped.
pub struct TestPeer {
    output: Output,
    dir: TempDir,
    _runtime: Runtime,
}

impl TestPeer {
    /// Joins the repo at `url`, and may contact only `nodes`.
    pub fn join(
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

    pub fn output(&self) -> String {
        self.output.text()
    }

    /// Everything that it saved, sorted by name.
    pub fn files(&self) -> Vec<PathBuf> {
        let files = fs::read_dir(self.dir.path().join("messages/1")).unwrap();
        let mut files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
        files.sort();
        files
    }

    /// The names of the messages that it saved, and their exact bytes.
    pub fn messages(&self) -> Vec<(String, Vec<u8>)> {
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

pub fn names(messages: &[(String, Vec<u8>)]) -> Vec<&str> {
    messages.iter().map(|(name, _)| name.as_str()).collect()
}

/// What a node offers to whoever asks it at the address in this URL.
pub fn offered_at(network: &Network, node: &Node, url: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let output = Output::default();
    let transport = Loopback {
        network: network.dir.path().to_owned(),
        node: dir.path().to_owned(),
    };
    let options = Options {
        url: RepoUrl::parse(url).unwrap(),
        misbehaviour: None,
        nodes: vec![node.data_dir()],
        messages: dir.path().join("messages"),
    };
    let asked = ask(transport, WAITS, &options, output.clone());
    Runtime::new().unwrap().block_on(asked).unwrap();
    let output = output.text();
    let offers = output.lines().filter(|line| line.starts_with("It offers "));
    offers.map(str::to_owned).collect()
}
