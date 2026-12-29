//! TEST ONLY: connects nodes on one computer through Unix sockets, without Tor.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use crate::transport::Transport;

/// Each peer is a socket in `dir`, named after the peer.
pub struct Loopback {
    pub dir: PathBuf,
}

impl Loopback {
    pub fn listen(&self, name: &str) -> io::Result<UnixListener> {
        UnixListener::bind(self.dir.join(name))
    }
}

impl Transport for Loopback {
    type Stream = UnixStream;

    fn connect(&self, peer: &str) -> io::Result<UnixStream> {
        UnixStream::connect(self.dir.join(peer))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    #[test]
    fn connects_only_to_a_listening_peer() {
        let dir = std::env::temp_dir().join(format!("gittorrent-loopback-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let net = Loopback { dir: dir.clone() };

        let listener = net.listen("alice").unwrap();
        let mut sent = net.connect("alice").unwrap();
        sent.write_all(b"hello").unwrap();
        drop(sent);
        let mut received = String::new();
        let (mut stream, _) = listener.accept().unwrap();
        stream.read_to_string(&mut received).unwrap();
        let missing = net.connect("bob");

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(received, "hello");
        assert!(missing.is_err());
    }
}
