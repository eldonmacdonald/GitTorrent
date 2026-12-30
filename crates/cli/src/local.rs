//! How commands talk to the daemon: through a socket that only this user can
//! open. Every connection carries one request and its answer. Before the answer
//! to a download come its pieces.

use std::error::Error;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use gittorrent_core::chunks::PackId;
use gittorrent_core::files::{create_private_dir, describe};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{RepoId, State};
use gittorrent_core::url::RepoUrl;
use gittorrent_net::swarm::{Piece, Summary};
use serde::{Deserialize, Serialize};

const START_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Serve a stored repo to other nodes, unless that is already happening.
    Host(RepoId),
    /// Wait until other nodes can reach a repo that is being served.
    WaitUntilReachable(RepoId),
    /// Stop serving a repo, and delete what is stored for it.
    Remove(RepoId),
    /// Get a repo's state from this node or from the given peers.
    State(RepoId, Vec<OnionAddress>),
    /// Get some of a repo's packs from this node or from the given peers.
    Download(RepoId, Vec<OnionAddress>, Vec<PackId>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    Address(OnionAddress),
    State(State),
    Piece(Piece),
    Downloaded(Summary),
    Done,
}

/// What the daemon sends: the length of the answer or error, then itself.
pub(crate) fn encode(answer: &Result<Answer, String>) -> io::Result<Vec<u8>> {
    let content = postcard::to_allocvec(answer).map_err(io::Error::other)?;
    let length = u32::try_from(content.len()).map_err(io::Error::other)?;
    Ok([&length.to_be_bytes()[..], &content].concat())
}

/// The files with which the daemon and the commands find each other.
pub(crate) struct Files {
    pub dir: PathBuf,
    pub socket: PathBuf,
    /// Contains the daemon's process ID, and is locked while it runs.
    pub pid: PathBuf,
    /// What the daemon prints when a command started it.
    pub log: PathBuf,
}

impl Files {
    pub fn new(data_dir: &Path) -> Self {
        let dir = data_dir.join("daemon");
        Self {
            socket: dir.join("socket"),
            pid: dir.join("pid"),
            log: dir.join("log"),
            dir,
        }
    }
}

/// Makes the daemon serve a repo, and returns the address where it does.
pub fn host(data_dir: &Path, repo: RepoId) -> Result<OnionAddress, Box<dyn Error>> {
    match ask(data_dir, &Request::Host(repo))? {
        Answer::Address(address) => Ok(address),
        answer => Err(unexpected(&answer)),
    }
}

pub fn wait_until_reachable(data_dir: &Path, repo: RepoId) -> Result<(), Box<dyn Error>> {
    ask_to_do(data_dir, &Request::WaitUntilReachable(repo))
}

pub fn remove(data_dir: &Path, repo: RepoId) -> Result<(), Box<dyn Error>> {
    ask_to_do(data_dir, &Request::Remove(repo))
}

/// Gets the current state of the repo at a URL.
pub fn state(data_dir: &Path, url: RepoUrl) -> Result<State, Box<dyn Error>> {
    match ask(data_dir, &Request::State(url.repo, url.peers))? {
        Answer::State(state) => Ok(state),
        answer => Err(unexpected(&answer)),
    }
}

fn ask_to_do(data_dir: &Path, request: &Request) -> Result<(), Box<dyn Error>> {
    match ask(data_dir, request)? {
        Answer::Done => Ok(()),
        answer => Err(unexpected(&answer)),
    }
}

fn unexpected(answer: &Answer) -> Box<dyn Error> {
    format!("the daemon gave an answer that doesn't fit: {answer:?}").into()
}

/// Gets packs of the repo at a URL, and passes on each piece as it arrives.
pub fn download(
    data_dir: &Path,
    url: RepoUrl,
    packs: Vec<PackId>,
    mut pass_on: impl FnMut(Piece) -> Result<(), Box<dyn Error>>,
) -> Result<Summary, Box<dyn Error>> {
    let mut answers = send(data_dir, &Request::Download(url.repo, url.peers, packs))?;
    loop {
        match answers.next()? {
            Answer::Piece(piece) => pass_on(piece)?,
            Answer::Downloaded(summary) => return Ok(summary),
            answer => return Err(unexpected(&answer)),
        }
    }
}

fn ask(data_dir: &Path, request: &Request) -> Result<Answer, Box<dyn Error>> {
    send(data_dir, request)?.next()
}

/// Sends a request to the daemon, which is started if it isn't running.
fn send(data_dir: &Path, request: &Request) -> Result<Answers, Box<dyn Error>> {
    let files = Files::new(data_dir);
    let mut stream = connect(&files)?;
    let request = postcard::to_allocvec(request)?;
    // This fails if the daemon stops. Reading the answer then fails too, and
    // finds out why.
    let _ = stream
        .write_all(&request)
        .and_then(|()| stream.shutdown(Shutdown::Write));
    Ok(Answers { files, stream })
}

/// What the daemon sends back.
struct Answers {
    files: Files,
    stream: UnixStream,
}

impl Answers {
    fn next(&mut self) -> Result<Answer, Box<dyn Error>> {
        let content = self.read().map_err(|_| why_it_stopped(&self.files))?;
        let answer: Result<Answer, String> = postcard::from_bytes(&content)
            .map_err(|_| "the daemon is from another version of GitTorrent")?;
        Ok(answer?)
    }

    fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut length = [0; 4];
        self.stream.read_exact(&mut length)?;
        let mut content = vec![0; u32::from_be_bytes(length) as usize];
        self.stream.read_exact(&mut content)?;
        Ok(content)
    }
}

fn connect(files: &Files) -> Result<UnixStream, Box<dyn Error>> {
    let describe = |e| describe(e, "can't connect to the daemon through", &files.socket);
    let is_stopped =
        |e: &io::Error| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused);
    match UnixStream::connect(&files.socket) {
        Err(e) if is_stopped(&e) => {}
        result => return Ok(result.map_err(describe)?),
    }

    let mut daemon = start(files)?;
    let start = Instant::now();
    loop {
        // Another command can have started one at the same moment. Then this one
        // ends without an error, and the other one answers.
        let failed = daemon.try_wait()?.is_some_and(|status| !status.success());
        match UnixStream::connect(&files.socket) {
            Err(e) if is_stopped(&e) => {
                if failed {
                    return Err(why_it_stopped(files).into());
                }
                if start.elapsed() > START_TIMEOUT {
                    return Err(describe(e).into());
                }
            }
            result => return Ok(result.map_err(describe)?),
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Starts a daemon that keeps running after this command and its terminal.
fn start(files: &Files) -> io::Result<Child> {
    let open_log = || {
        create_private_dir(&files.dir)?;
        let log = File::options().append(true).create(true).open(&files.log)?;
        // Only what the newest daemon says matters.
        log.set_len(0)?;
        Ok((log.try_clone()?, log))
    };
    let (stdout, stderr) = open_log().map_err(|e| describe(e, "can't write", &files.log))?;
    // Both programs are in the same folder.
    let program = env::current_exe()?.with_file_name("gittorrent");
    Command::new(&program)
        .args(["daemon", "run"])
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        // Otherwise Ctrl+C would stop it along with this command.
        .process_group(0)
        .spawn()
        .map_err(|e| describe(e, "can't run", &program))
}

fn why_it_stopped(files: &Files) -> String {
    let log = fs::read(&files.log).unwrap_or_default();
    explain(&String::from_utf8_lossy(&log), &files.log)
}

fn explain(log: &str, path: &Path) -> String {
    // Arti ends the program when the Tor network stops supporting its version.
    if log.contains("unsupported software version") {
        return "this version of GitTorrent is too old for the Tor network. Update GitTorrent, then try again".to_owned();
    }
    match log
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("error: "))
    {
        Some(error) => error.to_owned(),
        None => format!(
            "the daemon stopped unexpectedly. What it said last is in {}",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_why_the_daemon_stopped() {
        let path = Path::new("/node/daemon/log");
        for (log, reason) in [
            ("", "/node/daemon/log"),
            ("thread 'main' panicked\n", "/node/daemon/log"),
            ("note\nerror: can't write /x\n", "can't write /x"),
            // What Arti 0.49 prints.
            (
                "Shutting down because of unsupported software version.\nError was:\n…\n",
                "Update GitTorrent",
            ),
        ] {
            let explained = explain(log, path);
            assert!(explained.contains(reason), "{explained}");
        }
    }
}
