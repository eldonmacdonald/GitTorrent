//! How commands talk to the daemon: through a socket that only this user can
//! open. Every connection carries one request and its answer. Before the answer
//! to a download come its pieces and how far it is.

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
use gittorrent_core::identity::Passphrase;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Genesis, Patch, PatchId, Records, RepoId, State};
use gittorrent_core::url::RepoUrl;
use gittorrent_net::monitor::Activity;
use gittorrent_net::swarm::{Piece, Progress, Summary};
use gittorrent_net::transport::Network;
use serde::{Deserialize, Serialize};

use crate::sending::Spread;
use crate::sync::{Doubt, Syncs};

pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Serve a stored repo to other nodes, unless that is already happening.
    Host(RepoId),
    /// Wait until other nodes can reach a repo that is being served.
    WaitUntilReachable(RepoId),
    /// Find out who else has the newest state of a repo.
    FindCopies(RepoId),
    /// Stop serving a repo, and delete what is stored for it.
    Remove(RepoId),
    /// Get a repo's records from this node or from the given peers.
    Records(RepoId, Vec<OnionAddress>),
    /// Get some of a repo's packs from this node or from the given peers.
    Download(RepoId, Vec<OnionAddress>, Vec<PackId>),
    /// Tell what is going on.
    Status,
    /// Decrypt the key and keep it for a limited time, which starts now.
    Unlock(Passphrase),
    /// Tell whether the key is unlocked.
    CheckKey,
    /// Sign the records of a new repo.
    SignNewRepo(Genesis, State),
    /// Sign the next state of a repo.
    Sign(State),
    /// Give a repo's newest state to those who share the repo, including the given peers,
    /// until one of them has it.
    Spread(RepoId, Vec<OnionAddress>),
    /// Send a repo's new patch once it is due. The given peers may share the repo too.
    WaitToSend(RepoId, Vec<OnionAddress>),
    /// Give a patch that was submitted here to others now, until one of them has it.
    SendPatch(RepoId, PatchId),
    /// Sign a patch.
    SignPatch(Patch),
    /// Get new patches from those who share a repo, including the given peers.
    GetPatches(RepoId, Vec<OnionAddress>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    Address(OnionAddress),
    Peers(Vec<OnionAddress>),
    Records(Records),
    /// Those that this node has, and why no peer could tell whether there are newer
    /// ones.
    OnlyStored(Records, Doubt),
    Downloading(Downloading),
    Downloaded(Summary),
    Done,
    Status(Status),
    Signed(Vec<u8>),
    /// It can't sign without the passphrase.
    Locked,
    /// Whether another node has the state or patch too.
    Spread(Spread),
}

/// What the daemon sends during a download.
#[derive(Debug, Serialize, Deserialize)]
pub enum Downloading {
    Piece(Piece),
    /// This comes before the first piece from another node, and whenever there is
    /// something new to show.
    Progress(Progress),
}

/// What only the daemon knows.
#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub network: Network,
    /// The repos that it serves, and where.
    pub served: Vec<(RepoId, OnionAddress)>,
    pub activity: Activity,
    /// The syncs of each repo that it serves.
    pub syncs: Vec<(RepoId, Syncs)>,
    /// Who else may share each of these repos.
    pub known: Vec<(RepoId, Vec<OnionAddress>)>,
}

/// What the daemon sends: the length of the answer or error, then itself.
pub(crate) fn encode(answer: &Result<Answer, String>) -> io::Result<Vec<u8>> {
    let content = postcard::to_allocvec(answer).map_err(io::Error::other)?;
    let length = u32::try_from(content.len()).map_err(io::Error::other)?;
    Ok([&length.to_be_bytes()[..], &content].concat())
}

/// What the daemon prints when it is told to stop.
pub(crate) const STOPPED: &str = "The daemon was stopped.";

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

/// Lists others who have the newest state of a stored repo. If nobody is known to have
/// it, this fails with the reason.
pub fn find_copies(data_dir: &Path, repo: RepoId) -> Result<Vec<OnionAddress>, Box<dyn Error>> {
    match ask(data_dir, &Request::FindCopies(repo))? {
        Answer::Peers(peers) => Ok(peers),
        answer => Err(unexpected(&answer)),
    }
}

/// Makes the daemon stop serving a repo, and deletes everything that this node has of it.
pub fn remove(data_dir: &Path, repo: RepoId) -> Result<(), Box<dyn Error>> {
    ask_to_do(data_dir, &Request::Remove(repo))
}

/// Gets the current records of the repo at a URL. If only this node has them, it also
/// returns the reason, since there can be newer ones.
pub fn records(data_dir: &Path, url: RepoUrl) -> Result<(Records, Option<Doubt>), Box<dyn Error>> {
    match ask(data_dir, &Request::Records(url.repo, url.peers))? {
        Answer::Records(records) => Ok((records, None)),
        Answer::OnlyStored(records, doubt) => Ok((records, Some(doubt))),
        answer => Err(unexpected(&answer)),
    }
}

/// Gives the newest state of the repo at a URL to others who share the repo. This waits until
/// one of them has it, or none can be reached.
pub fn spread(data_dir: &Path, url: RepoUrl) -> Result<Spread, Box<dyn Error>> {
    ask_to_spread(data_dir, &Request::Spread(url.repo, url.peers))
}

/// Does the same with a patch that is waiting to be sent.
pub fn send_patch(data_dir: &Path, repo: RepoId, patch: PatchId) -> Result<Spread, Box<dyn Error>> {
    ask_to_spread(data_dir, &Request::SendPatch(repo, patch))
}

fn ask_to_spread(data_dir: &Path, request: &Request) -> Result<Spread, Box<dyn Error>> {
    match ask(data_dir, request)? {
        Answer::Spread(spread) => Ok(spread),
        answer => Err(unexpected(&answer)),
    }
}

/// Makes the daemon send a new patch for the repo at a URL once it is due.
pub fn wait_to_send(data_dir: &Path, url: RepoUrl) -> Result<(), Box<dyn Error>> {
    ask_to_do(data_dir, &Request::WaitToSend(url.repo, url.peers))
}

/// Gets new patches for the repo at a URL from others who share it. If some are slow, the
/// daemon goes on after this returns.
pub fn get_patches(data_dir: &Path, url: RepoUrl) -> Result<(), Box<dyn Error>> {
    ask_to_do(data_dir, &Request::GetPatches(url.repo, url.peers))
}

/// Asks the daemon what is going on. Returns `None` if it isn't running, instead
/// of starting it.
pub fn status(data_dir: &Path) -> Result<Option<Status>, Box<dyn Error>> {
    let files = Files::new(data_dir);
    let stream = match UnixStream::connect(&files.socket) {
        Err(e) if is_stopped(&e) => return Ok(None),
        result => result.map_err(|e| describe_socket(e, &files))?,
    };
    match send_through(stream, files, &Request::Status)?.next()? {
        Answer::Status(status) => Ok(Some(status)),
        answer => Err(unexpected(&answer)),
    }
}

/// Like `host`, but fails if the daemon isn't running, instead of starting it.
pub fn host_if_running(data_dir: &Path, repo: RepoId) -> Result<OnionAddress, Box<dyn Error>> {
    let files = Files::new(data_dir);
    let stream = UnixStream::connect(&files.socket)?;
    match send_through(stream, files, &Request::Host(repo))?.next()? {
        Answer::Address(address) => Ok(address),
        answer => Err(unexpected(&answer)),
    }
}

/// Unlocks the key, or restarts the time after which it locks.
pub fn unlock(data_dir: &Path, passphrase: Passphrase) -> Result<(), Box<dyn Error>> {
    ask_to_do(data_dir, &Request::Unlock(passphrase))
}

pub fn is_unlocked(data_dir: &Path) -> Result<bool, Box<dyn Error>> {
    match ask(data_dir, &Request::CheckKey)? {
        Answer::Done => Ok(true),
        Answer::Locked => Ok(false),
        answer => Err(unexpected(&answer)),
    }
}

/// Signs the records of a new repo, or returns `None` if the key is locked.
pub fn sign_new_repo(
    data_dir: &Path,
    genesis: &Genesis,
    state: &State,
) -> Result<Option<Records>, Box<dyn Error>> {
    let request = Request::SignNewRepo(genesis.clone(), state.clone());
    match ask(data_dir, &request)? {
        Answer::Records(records) => Ok(Some(records)),
        Answer::Locked => Ok(None),
        answer => Err(unexpected(&answer)),
    }
}

/// Does the same as `State::sign`, or returns `None` if the key is locked.
pub fn sign(data_dir: &Path, state: &State) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    ask_to_sign(data_dir, &Request::Sign(state.clone()))
}

/// Does the same as `Patch::sign`, or returns `None` if the key is locked.
pub fn sign_patch(data_dir: &Path, patch: &Patch) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    ask_to_sign(data_dir, &Request::SignPatch(patch.clone()))
}

fn ask_to_sign(data_dir: &Path, request: &Request) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    match ask(data_dir, request)? {
        Answer::Signed(signed) => Ok(Some(signed)),
        Answer::Locked => Ok(None),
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

/// Gets packs of the repo at a URL, and passes on each piece and all progress at once.
pub fn download(
    data_dir: &Path,
    url: RepoUrl,
    packs: Vec<PackId>,
    mut pass_on: impl FnMut(Downloading) -> Result<(), Box<dyn Error>>,
) -> Result<Summary, Box<dyn Error>> {
    let mut answers = send(data_dir, &Request::Download(url.repo, url.peers, packs))?;
    loop {
        match answers.next()? {
            Answer::Downloading(part) => pass_on(part)?,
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
    send_through(connect(&files)?, files, request)
}

fn send_through(
    mut stream: UnixStream,
    files: Files,
    request: &Request,
) -> Result<Answers, Box<dyn Error>> {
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

/// Whether connecting failed because no daemon is running.
pub(crate) fn is_stopped(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::ConnectionRefused
    )
}

pub(crate) fn describe_socket(error: io::Error, files: &Files) -> io::Error {
    describe(error, "can't connect to the daemon through", &files.socket)
}

fn connect(files: &Files) -> Result<UnixStream, Box<dyn Error>> {
    let describe = |e| describe_socket(e, files);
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

/// The program that runs the daemon. Both programs are in the same folder.
pub(crate) fn program() -> io::Result<PathBuf> {
    Ok(env::current_exe()?.with_file_name("gittorrent"))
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
    let program = program()?;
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
    if log.lines().any(|line| line == STOPPED) {
        return "the daemon was stopped before this was finished. To start it again, run the same command again".to_owned();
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
            (
                "error: an older one\nThe daemon was stopped.\n",
                "run the same command again",
            ),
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
