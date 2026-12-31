//! Stops the daemon. It stays off until a command needs it.

use std::error::Error;
use std::fs::{File, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use gittorrent_core::files::describe;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal, test_kill_process};
use rustix::time::Timespec;

use crate::local::{Files, START_TIMEOUT, describe_socket, is_stopped};

const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Stops the daemon of this data folder, and waits until it has ended. Returns whether
/// one was running.
pub fn stop(data_dir: &Path) -> Result<bool, Box<dyn Error>> {
    let files = Files::new(data_dir);
    let Some(stream) = connect(&files)? else {
        return Ok(false);
    };
    // The ID in the file would mean another process here if the daemon runs in a container.
    // The kernel knows the right one, and a daemon from another version doesn't have to
    // understand any request.
    let Some(pid) = peer(stream)? else {
        return Err("the daemon runs in a container, so it can be stopped only there".into());
    };
    end(pid, STOP_TIMEOUT)?;
    Ok(true)
}

/// Connects to the daemon, or returns `None` if none is running. One that is still
/// starting doesn't accept connections yet.
fn connect(files: &Files) -> Result<Option<UnixStream>, Box<dyn Error>> {
    let start = Instant::now();
    loop {
        match UnixStream::connect(&files.socket) {
            Err(e) if is_stopped(&e) => {
                let is_running =
                    is_locked(&files.pid).map_err(|e| describe(e, "can't check", &files.pid))?;
                if !is_running {
                    return Ok(None);
                }
                if start.elapsed() > START_TIMEOUT {
                    return Err(describe_socket(e, files).into());
                }
            }
            result => return Ok(Some(result.map_err(|e| describe_socket(e, files))?)),
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Whether a daemon has this file locked, which it does from its start to its end.
fn is_locked(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// The process at the other end of a socket, or `None` if it isn't visible from here.
fn peer(stream: UnixStream) -> io::Result<Option<Pid>> {
    stream.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let _entered = runtime.enter();
    let peer = tokio::net::UnixStream::from_std(stream)?.peer_cred()?;
    Ok(peer.pid().and_then(Pid::from_raw))
}

/// Asks a process to end, and waits until it has.
fn end(pid: Pid, timeout: Duration) -> Result<(), Box<dyn Error>> {
    // Unlike the ID, this never refers to another process.
    let process = match pidfd_open(pid, PidfdFlags::empty()) {
        Err(Errno::SRCH) => return Ok(()),
        result => result?,
    };
    match pidfd_send_signal(&process, Signal::TERM) {
        Err(Errno::SRCH) => return Ok(()),
        result => result?,
    }
    let start = Instant::now();
    loop {
        let left = Timespec::try_from(timeout.saturating_sub(start.elapsed()))?;
        match poll(&mut [PollFd::new(&process, PollFlags::IN)], Some(&left)) {
            Ok(0) => {
                let pid = pid.as_raw_nonzero();
                return Err(format!(
                    "the daemon didn't stop within {} seconds. To end it by force, run: kill -KILL {pid}",
                    timeout.as_secs()
                )
                .into());
            }
            Err(Errno::INTR) => {}
            result => {
                result?;
                break;
            }
        }
    }
    // It has ended, but programs like pgrep list it until its parent takes note. That is
    // usually at once, and never matters to GitTorrent.
    let start = Instant::now();
    while test_kill_process(pid).is_ok() && start.elapsed() < Duration::from_secs(1) {
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};

    use super::*;

    fn pid(process: &Child) -> Pid {
        Pid::from_child(process)
    }

    #[test]
    fn waits_for_a_daemon_that_is_still_starting() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path());
        assert!(connect(&files).unwrap().is_none());
        fs::create_dir(&files.dir).unwrap();
        // What a daemon that crashed leaves behind.
        drop(UnixListener::bind(&files.socket).unwrap());
        let lock = File::create(&files.pid).unwrap();
        assert!(connect(&files).unwrap().is_none());

        lock.lock().unwrap();
        let stream = thread::scope(|scope| {
            let stream = scope.spawn(|| connect(&files).unwrap());
            thread::sleep(Duration::from_millis(100));
            assert!(!stream.is_finished());
            fs::remove_file(&files.socket).unwrap();
            let _listener = UnixListener::bind(&files.socket).unwrap();
            stream.join().unwrap()
        });
        let own = Pid::from_raw(std::process::id().cast_signed());
        assert_eq!(peer(stream.unwrap()).unwrap(), own);
    }

    #[test]
    fn a_process_that_has_ended_needs_nothing() {
        let mut process = Command::new("sleep").arg("1000").spawn().unwrap();
        let pid = pid(&process);
        // Its parent, which is this test, hasn't taken note of the end the second time.
        for _ in 0..2 {
            end(pid, STOP_TIMEOUT).unwrap();
        }
        process.wait().unwrap();
        end(pid, STOP_TIMEOUT).unwrap();
    }

    #[test]
    fn says_how_to_end_a_process_that_ignores_it() {
        let mut process = Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; exec sleep 1000"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 6];
        let mut output = process.stdout.take().unwrap();
        output.read_exact(&mut ready).unwrap();
        let error = end(pid(&process), Duration::from_millis(50)).unwrap_err();
        let advice = format!("run: kill -KILL {}", process.id());
        assert!(error.to_string().ends_with(&advice), "{error}");
        process.kill().unwrap();
        process.wait().unwrap();
    }
}
