//! Offers more than other nodes accept, and finds out whether they download any of it.

use std::fmt;
use std::time::Duration;

use gittorrent_net::protocol::{Error, VERSION};
use tokio::io::{self, AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::observe::Log;

/// An answer with this many bytes. As an error, it stops the peer from answering in the
/// usual way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Oversized(pub u32);

impl fmt::Display for Oversized {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the answer has {} bytes", self.0)
    }
}

impl std::error::Error for Oversized {}

impl Oversized {
    /// Returns what to offer, if that is why the peer stopped answering.
    pub fn from_error(error: &Error) -> Option<Self> {
        let Error::Connection(error) = error else {
            return None;
        };
        error.get_ref()?.downcast_ref().copied()
    }

    /// Says how long the answer is, as every message does first. The other node should
    /// close the connection because of that. If it still hasn't after `wait`, it gets the
    /// rest, which has no meaning. Logs which of these happened.
    ///
    /// Sending the rest at once would show less: some of it would be on its way before the
    /// other node could refuse it.
    pub async fn offer<S>(self, stream: &mut S, wait: Duration, log: &Log)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let header = [&[VERSION][..], &self.0.to_be_bytes()].concat();
        let sent = async {
            stream.write_all(&header).await?;
            stream.flush().await
        };
        if sent.await.is_err() {
            log.say("The other node closed the connection before it got the length.");
            return;
        }
        // It may have asked for more in the meantime. This ends with the connection.
        let closed = timeout(wait, io::copy(stream, &mut io::sink())).await;
        if closed.is_ok() {
            log.say(&format!(
                "Refused: the other node closed the connection after it got the length. It downloaded 0 of the {} bytes.",
                self.0
            ));
            return;
        }
        log.say("NOT refused: the other node is waiting for the rest, so it gets that now.");
        let part = [0; 64 * 1024];
        let mut taken = 0;
        while taken < self.0 as usize {
            let count = part.len().min(self.0 as usize - taken);
            if stream.write_all(&part[..count]).await.is_err() {
                break;
            }
            taken += count;
        }
        let _ = stream.flush().await;
        log.say(&format!(
            "The other node downloaded about {taken} of the {} bytes.",
            self.0
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, duplex};

    use super::*;

    const WAIT: Duration = Duration::from_secs(30);

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Write::write(&mut *self.0.lock().unwrap(), bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Offers 200,000 bytes to a node that takes at most `accepts` of them. Returns what
    /// arrived there, and what was logged.
    async fn offer_to(accepts: Option<u64>) -> (Vec<u8>, String) {
        let dir = tempfile::tempdir().unwrap();
        let output = Output::default();
        let log = Log::new(dir.path(), output.clone()).unwrap();
        let (mut peer, mut node) = duplex(1000);
        let offer = async {
            Oversized(200_000).offer(&mut peer, WAIT, &log).await;
            drop(peer);
        };
        let receive = async {
            // It asked for something else too, which doesn't look like an answer.
            node.write_all(b"another request").await.unwrap();
            let mut received = vec![0; 5];
            node.read_exact(&mut received).await.unwrap();
            if let Some(accepts) = accepts {
                let mut rest = node.take(accepts);
                rest.read_to_end(&mut received).await.unwrap();
            }
            received
        };
        let ((), received) = tokio::join!(offer, receive);
        let logged = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        (received, logged)
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_hangs_up_gets_only_the_length() {
        let (received, logged) = offer_to(None).await;
        assert_eq!(
            received,
            [&[VERSION][..], &200_000u32.to_be_bytes()].concat()
        );
        assert!(logged.starts_with("Refused: "), "{logged}");
        assert!(logged.contains("downloaded 0 of the 200000 bytes"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_doesnt_refuse_is_noticed() {
        let (received, logged) = offer_to(Some(u64::MAX)).await;
        assert_eq!(received.len(), 5 + 200_000);
        assert!(logged.starts_with("NOT refused: "), "{logged}");
        assert!(logged.contains("downloaded about 200000 of the 200000 bytes"));

        // It can also change its mind.
        let (_, logged) = offer_to(Some(100_000)).await;
        assert!(logged.contains("downloaded about 65536 of the 200000 bytes"));
    }

    #[test]
    fn other_errors_have_nothing_to_offer() {
        let oversized = Error::Connection(io::Error::other(Oversized(9)));
        assert_eq!(Oversized::from_error(&oversized), Some(Oversized(9)));
        let lost = Error::Connection(io::ErrorKind::ConnectionReset.into());
        for error in [
            lost,
            Error::Connection(io::Error::other("x")),
            Error::Malformed,
        ] {
            assert_eq!(Oversized::from_error(&error), None);
        }
    }
}
