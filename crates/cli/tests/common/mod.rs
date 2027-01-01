//! Nodes for tests, which connect to each other without Tor.
#![allow(dead_code, reason = "each test program uses only some of this")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gittorrent_net::protocol::Answer;
use tempfile::TempDir;

const GITTORRENT: &str = env!("CARGO_BIN_EXE_gittorrent");

pub const PASSPHRASE: &str = "correct horse";

/// Joins nodes to each other.
#[derive(Clone)]
pub struct Network {
    pub dir: Arc<TempDir>,
}

impl Network {
    pub fn new() -> Self {
        Self {
            dir: Arc::new(tempfile::tempdir().unwrap()),
        }
    }

    /// Cuts every node off from the others.
    pub fn take_down(&self) {
        fs::remove_dir_all(self.dir.path()).unwrap();
    }

    pub fn bring_back(&self) {
        fs::create_dir(self.dir.path()).unwrap();
    }
}

/// A user with their own home folder, git settings and GitTorrent data.
pub struct Node {
    pub home: TempDir,
    network: Network,
    /// The shortest time between two syncs, in milliseconds. Without it, there are
    /// none.
    pub sync: Option<u32>,
    /// The shortest time until a patch is sent, in milliseconds. Without it, patches wait as
    /// long as in a release.
    pub patch: Option<u32>,
}

impl Node {
    pub fn without_identity(network: &Network) -> Self {
        let node = Self {
            home: tempfile::tempdir().unwrap(),
            network: network.clone(),
            sync: None,
            patch: None,
        };
        for (setting, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("init.defaultBranch", "main"),
        ] {
            node.git(node.home.path(), &["config", "--global", setting, value]);
        }
        node
    }

    pub fn new(network: &Network) -> Self {
        let node = Self::without_identity(network);
        node.create_identity();
        node.unlock();
        node
    }

    /// Its key is locked at first.
    pub fn create_identity(&self) {
        self.create_identity_as("alice");
    }

    pub fn create_identity_as(&self, nickname: &str) {
        let input = format!("{nickname}\n{PASSPHRASE}\n{PASSPHRASE}\n");
        let (ok, _, error) = self.gittorrent(&["identity", "create"], &input);
        assert!(ok, "{error}");
    }

    /// Unlocks the key until the daemon stops, or for 15 minutes.
    pub fn unlock(&self) {
        let input = format!("{PASSPHRASE}\n");
        let (ok, _, error) = self.gittorrent(&["identity", "unlock"], &input);
        assert!(ok, "{error}");
    }

    /// Runs GitTorrent with this input. Returns whether it succeeded, then what it
    /// printed to stdout and stderr.
    pub fn gittorrent(&self, args: &[&str], input: &str) -> (bool, String, String) {
        let file = self.home.path().join("input");
        fs::write(&file, input).unwrap();
        let mut command = self.command(GITTORRENT, self.home.path());
        run(command.args(args).stdin(fs::File::open(file).unwrap()))
    }

    /// Runs a shell command in a terminal of its own. Waits for each prompt, then
    /// types the answer to it. Returns whether the command succeeded, then all that
    /// the terminal showed.
    pub fn in_terminal(
        &self,
        dir: &Path,
        command: &str,
        answers: &[(&str, &str)],
    ) -> (bool, String) {
        let mut terminal = self
            .command("script", dir)
            .args(["--quiet", "--return", "--command", command, "/dev/null"])
            .env_remove("GIT_TERMINAL_PROMPT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut keyboard = terminal.stdin.take().unwrap();
        let mut screen = terminal.stdout.take().unwrap();
        let mut shown = Vec::new();
        for (prompt, answer) in answers {
            let start = shown.len();
            while !String::from_utf8_lossy(&shown[start..]).contains(prompt) {
                let mut byte = [0];
                let count = screen.read(&mut byte).unwrap();
                let so_far = String::from_utf8_lossy(&shown);
                assert_eq!(count, 1, "it never asked {prompt:?}: {so_far}");
                shown.push(byte[0]);
            }
            writeln!(keyboard, "{answer}").unwrap();
        }
        screen.read_to_end(&mut shown).unwrap();
        let ok = terminal.wait().unwrap().success();
        (ok, String::from_utf8(shown).unwrap())
    }

    /// None of the developer's own settings reach the program.
    pub fn command(&self, program: &str, dir: &Path) -> Command {
        // Git finds git-remote-gittorrent there.
        let programs = Path::new(GITTORRENT).parent().unwrap().to_owned();
        let path = std::env::var_os("PATH").unwrap();
        let path = std::iter::once(programs).chain(std::env::split_paths(&path));
        let mut command = Command::new(program);
        command
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HOME", self.home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Far enough from UTC to stand out if it leaks.
            .env("TZ", "Asia/Kolkata")
            .env("GITTORRENT_TEST_NETWORK", self.network.dir.path())
            // Otherwise it could ask in the terminal that runs the tests.
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        if let Some(sync) = self.sync {
            command.env("GITTORRENT_TEST_SYNC", sync.to_string());
        }
        if let Some(patch) = self.patch {
            command.env("GITTORRENT_TEST_PATCH", patch.to_string());
        }
        command
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let (ok, output, error) = self.try_git(dir, args);
        assert!(ok, "git {args:?}: {error}");
        output
    }

    /// Returns whether it succeeded, then what it printed to stdout and stderr.
    pub fn try_git(&self, dir: &Path, args: &[&str]) -> (bool, String, String) {
        run(self.command("git", dir).args(args))
    }

    /// Runs git with a name, email and date that a push accepts, also in a repo that
    /// isn't shared yet. Without an identity, only the date is set.
    pub fn git_cleanly(&self, dir: &Path, args: &[&str]) -> String {
        let mut git = self.command("git", dir);
        for role in ["AUTHOR", "COMMITTER"] {
            git.env(format!("GIT_{role}_DATE"), "2026-01-01T00:00:00Z");
            if self.data_dir().join("identity").exists() {
                let email = format!("{}@gittorrent.invalid", self.fingerprint());
                git.env(format!("GIT_{role}_NAME"), self.nickname());
                git.env(format!("GIT_{role}_EMAIL"), email);
            }
        }
        let (ok, output, error) = run(git.args(args));
        assert!(ok, "git {args:?}: {error}");
        output
    }

    /// Creates a git repo with one commit on `main`, tagged `v1`, and a branch
    /// `side` with one more commit, tagged `v2`. `main` is checked out. Only the commit
    /// on `side` can be pushed later, because the other one has an exact time.
    pub fn repo(&self, name: &str) -> PathBuf {
        self.repo_with(name, &["init"])
    }

    pub fn repo_with(&self, name: &str, init: &[&str]) -> PathBuf {
        let dir = self.home.path().join(name);
        fs::create_dir(&dir).unwrap();
        self.git(&dir, init);
        self.git(&dir, &["commit", "--allow-empty", "--message=one"]);
        self.git(&dir, &["tag", "v1"]);
        self.git(&dir, &["switch", "--create", "side"]);
        self.git_cleanly(&dir, &["commit", "--allow-empty", "--message=two"]);
        self.git(&dir, &["tag", "v2"]);
        self.git(&dir, &["switch", "main"]);
        dir
    }

    /// Shares a repo with its history as it is. Returns whether it succeeded, then what it
    /// printed to stdout and stderr.
    pub fn init(&self, dir: &Path, args: &[&str]) -> (bool, String, String) {
        self.init_with(dir, args, "publish\n")
    }

    /// Does the same with these answers to how to share the history.
    pub fn init_with(&self, dir: &Path, args: &[&str], answers: &str) -> (bool, String, String) {
        let (input, mut answer) = io::pipe().unwrap();
        answer.write_all(answers.as_bytes()).unwrap();
        // Otherwise it would wait for more.
        drop(answer);
        let mut command = self.command(GITTORRENT, dir);
        run(command.arg("init").args(args).stdin(input))
    }

    /// Runs `gittorrent status`, which must succeed.
    pub fn status(&self, args: &[&str]) -> String {
        let mut command = self.command(GITTORRENT, self.home.path());
        let (ok, output, error) = run(command.arg("status").args(args));
        assert!(ok, "{error}");
        assert_eq!(error, "");
        output
    }

    pub fn fingerprint(&self) -> String {
        self.identity("Fingerprint: ")
    }

    pub fn nickname(&self) -> String {
        self.identity("Nickname: ")
    }

    /// What follows this in the output of `gittorrent identity show`.
    fn identity(&self, name: &str) -> String {
        let mut command = self.command(GITTORRENT, self.home.path());
        let (ok, output, error) = run(command.args(["identity", "show"]));
        assert!(ok, "{error}");
        let value = output.lines().find_map(|line| line.strip_prefix(name));
        value.expect(&output).trim().to_owned()
    }

    pub fn share(&self, dir: &Path, args: &[&str]) -> String {
        let (ok, output, error) = self.init(dir, args);
        assert!(ok, "{error}");
        output
    }

    /// Checks that `init` fails with this reason and leaves nothing behind.
    pub fn assert_refuses(&self, dir: &Path, reason: &str) {
        let (ok, output, error) = self.init(dir, &[]);
        assert!(!ok, "{output}");
        assert!(error.contains(reason), "{error}");
        assert_eq!(output, "");
        assert_eq!(self.stored_repos(), 0);
    }

    pub fn data_dir(&self) -> PathBuf {
        self.home.path().join(".local/share/gittorrent")
    }

    pub fn stored_repos(&self) -> usize {
        fs::read_dir(self.data_dir().join("repos")).map_or(0, Iterator::count)
    }

    /// Starts the daemon as something other than a command would.
    pub fn start_daemon(&self) -> Child {
        let mut command = self.command(GITTORRENT, self.home.path());
        command.args(["daemon", "run"]).spawn().unwrap()
    }

    /// The process IDs of this node's daemons, of which there should be only one.
    pub fn daemons(&self) -> Vec<String> {
        let home = format!("HOME={}", self.home.path().display());
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|process| {
                let process = process.ok()?.path();
                let read = |name| fs::read(process.join(name)).ok();
                let is_ours = fs::read_link(process.join("exe")).ok()? == Path::new(GITTORRENT)
                    && read("cmdline")?.ends_with(b"\0daemon\0run\0")
                    && read("environ")?
                        .split(|&byte| byte == 0)
                        .any(|variable| variable == home.as_bytes());
                is_ours.then(|| process.file_name().unwrap().to_str().unwrap().to_owned())
            })
            .collect()
    }

    /// Stops the daemon as abruptly as a crash would.
    pub fn stop_daemon(&self) {
        for pid in self.daemons() {
            let _ = Command::new("kill").args(["-KILL", &pid]).output();
            while !has_ended(&pid) {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop_daemon();
    }
}

/// The time at which `git_as` makes something.
const MIDNIGHT: &str = "2026-01-01T00:00:00Z";

pub fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// Runs git without the hook that hides times, and with these variables.
pub fn git_as(node: &Node, repo: &Path, variables: &[(&str, &str)], args: &[&str]) {
    let mut git = node.command("git", repo);
    git.env("GIT_AUTHOR_DATE", MIDNIGHT)
        .env("GIT_COMMITTER_DATE", MIDNIGHT)
        .envs(variables.iter().copied())
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args);
    let output = git.output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

/// Makes git able to sign, but only if it is asked to.
pub fn create_signing_key(node: &Node) {
    let key = node.home.path().join("key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "real-key", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    for (setting, value) in [
        ("gpg.format", "ssh"),
        ("user.signingKey", key.to_str().unwrap()),
    ] {
        let set = ["config", "--global", setting, value];
        node.git(node.home.path(), &set);
    }
}

/// Whether nothing of a process is left but its exit status, which its parent may
/// not have asked for yet. Until its last thread ends, it keeps its files locked
/// and its sockets open.
fn has_ended(pid: &str) -> bool {
    let process = Path::new("/proc").join(pid);
    let Ok(stat) = fs::read_to_string(process.join("stat")) else {
        return true;
    };
    let threads = fs::read_dir(process.join("task")).map_or(0, Iterator::count);
    stat.contains(") Z ") && threads <= 1
}

/// A command whose progress a test follows.
pub struct Watched {
    command: Child,
    stderr: ChildStderr,
    /// What it has printed to stderr.
    pub shown: String,
}

impl Watched {
    pub fn start(command: &mut Command, input: &str) -> Self {
        let mut command = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = command.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        let stderr = command.stderr.take().unwrap();
        Self {
            command,
            stderr,
            shown: String::new(),
        }
    }

    /// Waits until two peers are sending chunks at once and at least 20% has arrived.
    pub fn wait_until_partway(&mut self) {
        while self.percent() < 20 || !self.shown.contains("from 2 peers at once") {
            self.read_more();
        }
        assert!(self.percent() < 90, "{}", self.shown);
    }

    /// Waits until all chunks have arrived.
    pub fn wait_until_downloaded(&mut self) {
        while self.percent() < 100 {
            self.read_more();
        }
    }

    fn read_more(&mut self) {
        let mut part = [0; 1000];
        let count = self.stderr.read(&mut part).unwrap();
        assert!(count > 0, "it ended too early: {}", self.shown);
        self.shown += &String::from_utf8_lossy(&part[..count]);
    }

    fn percent(&self) -> usize {
        // The last line can be there only in part.
        let mut lines = self.shown.rsplit("Downloading: ");
        let percent = lines.find_map(|line| line.split_once("% (")?.0.parse().ok());
        percent.unwrap_or(0)
    }

    /// Returns whether it succeeded, then what it printed to stdout and stderr.
    pub fn finish(mut self) -> (bool, String, String) {
        self.stderr.read_to_string(&mut self.shown).unwrap();
        let output = self.command.wait_with_output().unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        (output.status.success(), printed, self.shown)
    }
}

/// Checks that a clone's summary has these peers, and that their chunks add up to all
/// that there are. Returns how many came from each.
pub fn shares<const N: usize>(shown: &str, peers: [&str; N]) -> [usize; N] {
    assert!(shown.contains(&format!(" MB from {N} peers:\n")), "{shown}");
    let shares = peers.map(|peer| {
        let end = format!(" from {peer}");
        let line = shown.lines().find_map(|line| line.strip_suffix(&end));
        let chunks = line.expect(shown).trim_start().split(' ').next();
        chunks.unwrap().parse().unwrap()
    });
    let (_, last) = shown.split_once("Downloading: 100% (").expect(shown);
    let (total, _) = last.split_once('/').unwrap();
    assert_eq!(shares.iter().sum::<usize>().to_string(), total, "{shown}");
    shares
}

fn run(command: &mut Command) -> (bool, String, String) {
    let output = command.output().unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// Set for the commit that a repo needs before `init`, which publishes the name and
/// time of such commits as they are. Those of later commits must be hidden.
pub const MADE_UP: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "Made Up"),
    ("GIT_AUTHOR_EMAIL", "made-up@example.com"),
    ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z"),
    ("GIT_COMMITTER_NAME", "Made Up"),
    ("GIT_COMMITTER_EMAIL", "made-up@example.com"),
    ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z"),
];

/// Everything in the git objects that nodes sent in these messages, which must be
/// chunks in the order in which they arrived. Git compresses the objects, so
/// searching the messages themselves doesn't find what is in them.
pub fn git_objects<'a>(messages: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let node = Node::without_identity(&Network::new());
    let dir = node.home.path();
    node.git(dir, &["init", "--quiet"]);
    let pack = dir.join("pack");
    for message in messages {
        // It follows the protocol version and the length.
        let Ok(Answer::Chunk(chunk)) = postcard::from_bytes(&message[5..]) else {
            panic!("this isn't a chunk: {message:?}");
        };
        fs::write(&pack, chunk).unwrap();
        // This fails unless the chunk is a whole pack, so nothing can be missed.
        let mut unpack = node.command("git", dir);
        unpack.args(["unpack-objects", "-q", "--strict"]);
        let (ok, _, error) = run(unpack.stdin(fs::File::open(&pack).unwrap()));
        assert!(ok, "{error}");
    }
    let mut print = node.command("git", dir);
    let print = print.args(["cat-file", "--batch-all-objects", "--batch"]);
    let output = print.output().unwrap();
    assert!(output.status.success());
    output.stdout
}

/// Checks that every date in these git objects is midnight UTC.
pub fn assert_times_are_hidden(objects: &str) {
    let mut dates = 0;
    for line in objects.lines() {
        let headers = ["author ", "committer ", "tagger "];
        if !headers.iter().any(|header| line.starts_with(header)) {
            continue;
        }
        let (_, seconds) = line
            .strip_suffix(" +0000")
            .and_then(|line| line.rsplit_once(' '))
            .expect(line);
        assert_eq!(seconds.parse::<u64>().unwrap() % 86400, 0, "{line}");
        dates += 1;
    }
    assert!(dates > 0, "{objects}");
}

/// The URL that `init` printed.
pub fn url(output: &str) -> &str {
    let url = output.lines().find_map(|line| line.strip_prefix("URL: "));
    url.expect(output)
}

pub const NEW: &str = "HEAD:refs/patches/new";

pub fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    node.home.path().join(folder)
}

pub fn commit(node: &Node, repo: &Path, contents: &str) {
    fs::write(repo.join("file"), contents).unwrap();
    node.git(repo, &["add", "file"]);
    node.git(repo, &["commit", "--quiet", "--message", contents]);
}

/// The URL of a node's only repo, with the node's own address.
pub fn url_on(node: &Node) -> String {
    let status = node.status(&[]);
    let mut lines = status.lines();
    let url = lines.find_map(|line| line.strip_prefix("  URL: "));
    url.expect(&status).to_owned()
}

/// Waits until `node` knows that `other` shares the repo too.
#[track_caller]
pub fn wait_until_known(node: &Node, other: &Node) {
    let url = url_on(other);
    let (_, address) = url.split_once("?peer=").unwrap();
    let start = Instant::now();
    while !node.status(&["--verbose"]).contains(address) {
        assert!(start.elapsed() < Duration::from_secs(20), "{address}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Starts a daemon that stops before the test ends.
pub fn start_daemon(node: &Node) {
    let mut daemon = node.start_daemon();
    while !node.status(&[]).starts_with("Daemon: running") {
        assert!(daemon.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(10));
    }
    thread::spawn(move || daemon.wait());
}

/// Submits the current commit, and returns the ID that this prints. Until it is sent, no other
/// node has it.
#[track_caller]
pub fn submit_later(node: &Node, repo: &Path) -> String {
    let (ok, output, error) = node.try_git(repo, &["push", "origin", NEW]);
    assert!(ok, "{output}{error}");
    assert!(error.contains("HEAD -> refs/patches/new"), "{error}");
    submitted(&error).to_owned()
}

/// Submits the current commit and sends it at once, which someone else must take.
#[track_caller]
pub fn submit(node: &Node, repo: &Path) -> String {
    let id = submit_later(node, repo);
    send_now(node, &id);
    id
}

/// The ID of the patch that a push submitted.
#[track_caller]
pub fn submitted(error: &str) -> &str {
    let id = error.lines().find_map(|line| {
        let line = line.strip_prefix("Submitted the patch ")?;
        line.strip_suffix('.')
    });
    id.expect(error)
}

/// Runs `gittorrent patch send`. Returns whether it succeeded, then what it printed to stdout
/// and stderr.
pub fn try_send(node: &Node, id: &str) -> (bool, String, String) {
    node.gittorrent(&["patch", "send", id], "")
}

#[track_caller]
pub fn send_now(node: &Node, id: &str) {
    let (ok, output, error) = try_send(node, id);
    assert!(ok && error.is_empty(), "{error}{}", node.status(&[]));
    let elsewhere = "Another computer has this patch too now";
    assert!(output.starts_with(elsewhere), "{output}");
}

/// Runs `gittorrent patch list`. Returns whether it succeeded, then what it printed to
/// stdout and stderr.
pub fn try_list(node: &Node, dir: &Path) -> (bool, String, String) {
    let mut list = node.command(GITTORRENT, dir);
    let output = list.args(["patch", "list"]).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let (printed, error) = (text(output.stdout), text(output.stderr));
    (output.status.success(), printed, error)
}

#[track_caller]
pub fn list(node: &Node, dir: &Path) -> String {
    let (ok, listed, error) = try_list(node, dir);
    assert!(ok && error.is_empty(), "{error}");
    listed
}

/// How a patch with this ID is listed.
pub fn entry(id: &str, title: &str, author: &Node) -> String {
    format!(
        "Patch {id}\n  Title:       {title}\n  Nickname:    {}\n  Fingerprint: {}\n",
        author.nickname(),
        author.fingerprint()
    )
}

pub const NO_PATCHES: &str =
    "There are no unmerged patches. To look for new ones, run: git fetch\n";

/// How many patches this node says that it has for its only repo.
pub fn stored(node: &Node) -> usize {
    let status = node.status(&[]);
    let mut lines = status.lines();
    let count = lines.find_map(|line| line.strip_prefix("  Stored patches:  "));
    count.expect(&status).parse().unwrap()
}

#[track_caller]
pub fn wait_until_stored(node: &Node, count: usize) {
    let start = Instant::now();
    while stored(node) != count {
        let status = node.status(&[]);
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Everything that a node has saved for the patches of its only repo.
pub fn files(node: &Node) -> BTreeMap<String, Vec<u8>> {
    let repo = fs::read_dir(node.data_dir().join("repos")).unwrap().next();
    let Ok(files) = fs::read_dir(repo.unwrap().unwrap().path().join("patches")) else {
        return BTreeMap::new();
    };
    let files = files.map(|file| file.unwrap());
    let read = files.map(|file| {
        let name = file.file_name().into_string().unwrap();
        (name, fs::read(file.path()).unwrap())
    });
    read.collect()
}
