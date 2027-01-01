//! Wraps a transport so that every message that arrives through it is printed
//! and saved, and so that it connects only to known nodes.

use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::StreamExt;
use gittorrent_core::files::create_private_dir;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_net::protocol::VERSION;
use gittorrent_net::transport::{Host, Network, Transport};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::readable::{Kind, describe};

/// Prints what happens, and saves each message in files.
pub struct Log {
    dir: PathBuf,
    state: Mutex<State>,
}

struct State {
    output: Box<dyn Write + Send>,
    messages: usize,
}

impl Log {
    /// Makes a new folder in `parent`, named after the first number that isn't
    /// used yet.
    pub fn new(parent: &Path, output: impl Write + Send + 'static) -> io::Result<Self> {
        create_private_dir(parent)?;
        let mut number = 1;
        let dir = loop {
            let dir = parent.join(number.to_string());
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => number += 1,
                Err(e) => return Err(e),
            }
        };
        let state = State {
            output: Box::new(output),
            messages: 0,
        };
        Ok(Self {
            dir,
            state: Mutex::new(state),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn say(&self, text: &str) {
        self.state.lock().unwrap().say(text);
    }

    /// Prints a message in readable form. Saves that form, and the exact bytes
    /// that arrived, so that nothing in them can be missed. Neither file says
    /// anything about the node that sent it or the time that isn't in the message.
    fn save(&self, message: &[u8], kind: Kind) -> io::Result<()> {
        let readable = describe(message, kind);
        let mut state = self.state.lock().unwrap();
        state.messages += 1;
        let name = format!("{:04}-{}", state.messages, readable.name);
        let path = self.dir.join(&name);
        let saved = fs::write(path.with_extension("bin"), message)
            .and_then(|()| fs::write(path.with_extension("txt"), &readable.text));
        let indented = readable.text.replace('\n', "\n    ");
        state.say(&format!("Received {name}:\n    {}", indented.trim_end()));
        if let Err(error) = &saved {
            state.say(&format!("error: can't save {}: {error}", path.display()));
        }
        saved
    }
}

impl State {
    fn say(&mut self, text: &str) {
        // Nothing can be done if nobody can read it any more.
        let _ = writeln!(self.output, "{text}").and_then(|()| self.output.flush());
    }
}

pub struct Observed<T> {
    transport: Arc<T>,
    /// The only addresses that it connects to.
    known: HashSet<OnionAddress>,
    log: Arc<Log>,
}

impl<T> Observed<T> {
    pub fn new(transport: Arc<T>, known: HashSet<OnionAddress>, log: Arc<Log>) -> Self {
        Self {
            transport,
            known,
            log,
        }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: Transport> Transport for Observed<T> {
    type Stream = ObservedStream<T::Stream>;

    async fn connect(&self, peer: OnionAddress) -> io::Result<Self::Stream> {
        if !self.known.contains(&peer) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let stream = self.transport.connect(peer).await?;
        Ok(ObservedStream::new(stream, Kind::Answer, self.log.clone()))
    }

    fn host(&self, repo: RepoId) -> io::Result<Host<Self::Stream>> {
        let host = self.transport.host(repo)?;
        let log = self.log.clone();
        let connections = host
            .connections
            .map(move |stream| ObservedStream::new(stream, Kind::Request, log.clone()));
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
}

/// Passes everything on, and logs each message once all of it has arrived.
pub struct ObservedStream<S> {
    stream: S,
    /// What the other side sends over this connection.
    kind: Kind,
    log: Arc<Log>,
    /// What isn't a complete message yet.
    received: Vec<u8>,
}

impl<S> ObservedStream<S> {
    fn new(stream: S, kind: Kind, log: Arc<Log>) -> Self {
        Self {
            stream,
            kind,
            log,
            received: Vec::new(),
        }
    }

    /// After accepting an offer, this side asks, so the other one sends answers.
    pub fn expect_answers(&mut self) {
        self.kind = Kind::Answer;
    }

    fn receive(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.received.extend(bytes);
        while let Some(message) = next_message(&mut self.received) {
            self.log.save(&message, self.kind)?;
        }
        Ok(())
    }
}

/// Takes the first message out of `received`, if all of it is there. What follows
/// another version number could mean anything, so it is never complete.
fn next_message(received: &mut Vec<u8>) -> Option<Vec<u8>> {
    let [VERSION, a, b, c, d, content @ ..] = &received[..] else {
        return None;
    };
    let length = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
    let end = received.len() - content.len() + length;
    (content.len() >= length).then(|| received.drain(..end).collect())
}

impl<S> Drop for ObservedStream<S> {
    fn drop(&mut self) {
        if !self.received.is_empty() {
            // `save` has already said so if this fails.
            let _ = self.log.save(&self.received, self.kind);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ObservedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        std::task::ready!(Pin::new(&mut this.stream).poll_read(context, buffer))?;
        Poll::Ready(this.receive(&buffer.filled()[before..]))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ObservedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use gittorrent_net::protocol::Request;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    fn repo() -> RepoId {
        RepoId::parse(&"ab".repeat(32)).unwrap()
    }

    fn request() -> Vec<u8> {
        let content = postcard::to_allocvec(&Request::Records(repo())).unwrap();
        let length = u32::try_from(content.len()).unwrap();
        [&[VERSION][..], &length.to_be_bytes(), &content].concat()
    }

    /// Sends `bytes` a few at a time, and returns the names and contents of the
    /// files with the exact messages.
    async fn save(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Log::new(dir.path(), io::sink()).unwrap());
        let (mut sender, receiver) = duplex(7);
        let mut receiver = ObservedStream::new(receiver, Kind::Request, log.clone());
        let mut passed_on = Vec::new();
        let send = async {
            sender.write_all(bytes).await.unwrap();
            drop(sender);
        };
        let (_, received) = tokio::join!(send, receiver.read_to_end(&mut passed_on));
        received.unwrap();
        assert_eq!(passed_on, bytes);
        drop(receiver);

        let mut files: Vec<_> = fs::read_dir(log.dir())
            .unwrap()
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().unwrap() == "bin")
            .collect();
        files.sort();
        for file in &files {
            assert!(file.with_extension("txt").exists());
        }
        files
            .iter()
            .map(|file| {
                let name = file.file_name().unwrap().to_str().unwrap();
                (name.to_owned(), fs::read(file).unwrap())
            })
            .collect()
    }

    #[tokio::test]
    async fn saves_the_exact_bytes_of_each_message() {
        let request = request();
        let saved = save(&[&request[..], &request].concat()).await;
        let expected = [
            ("0001-request-for-records.bin".to_owned(), request.clone()),
            ("0002-request-for-records.bin".to_owned(), request),
        ];
        assert_eq!(saved, expected);
    }

    #[tokio::test]
    async fn saves_what_isnt_a_complete_message_too() {
        let request = request();
        let incomplete = &request[..request.len() - 1];
        let other_version = [&[VERSION + 1][..], b"secret"].concat();
        for rest in [incomplete, &request[..1], &other_version] {
            let saved = save(&[&request, rest].concat()).await;
            assert_eq!(saved.len(), 2);
            let expected = ("0002-unreadable.bin".to_owned(), rest.to_owned());
            assert_eq!(saved[1], expected);
        }
        assert_eq!(save(&[]).await, []);
    }

    #[test]
    fn each_run_has_its_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        for number in ["1", "2", "3"] {
            let log = Log::new(dir.path(), io::sink()).unwrap();
            assert_eq!(log.dir(), dir.path().join(number));
        }
    }

    /// Fails the test if something connects through it.
    struct Unused;

    impl Transport for Unused {
        type Stream = tokio::io::DuplexStream;

        async fn connect(&self, peer: OnionAddress) -> io::Result<Self::Stream> {
            panic!("connected to {peer}");
        }

        fn host(&self, _: RepoId) -> io::Result<Host<Self::Stream>> {
            unreachable!()
        }

        fn problem(&self) -> Option<String> {
            None
        }

        async fn network(&self) -> Network {
            Network::Unused
        }

        fn circuit(&self, _: &Self::Stream) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn connects_only_to_known_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Log::new(dir.path(), io::sink()).unwrap());
        let known = HashSet::from([OnionAddress::from_public_key([1; 32])]);
        let observed = Observed::new(Arc::new(Unused), known, log);
        let stranger = OnionAddress::from_public_key([2; 32]);
        let refused = observed.connect(stranger).await.err().unwrap();
        assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    }
}
