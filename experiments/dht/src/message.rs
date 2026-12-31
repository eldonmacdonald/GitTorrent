//! What DHT nodes say to each other. Each connection carries one request and its
//! answer.

use std::io;

use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_LENGTH: u16 = 4096;

/// The only kind of address that fits in a message is an onion address.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Joins the DHT: tells the node's own address, and asks for the nodes closest to
    /// this one, to become known to them too.
    Join(OnionAddress, OnionAddress),
    /// Asks where a repo can be found. It doesn't say who asks.
    Find(RepoId),
    /// Tells that a repo can be found at this address.
    Announce(RepoId, OnionAddress),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// The closest nodes that this one knows.
    Closer(Vec<OnionAddress>),
    Found(Vec<OnionAddress>),
    Noted,
}

pub async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> io::Result<()> {
    let content = postcard::to_allocvec(message).map_err(io::Error::other)?;
    let length = u16::try_from(content.len()).map_err(io::Error::other)?;
    stream.write_all(&length.to_be_bytes()).await?;
    stream.write_all(&content).await?;
    stream.flush().await
}

pub async fn receive<M: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<M> {
    let length = stream.read_u16().await?;
    if length > MAX_LENGTH {
        return Err(io::Error::other("the message is too long"));
    }
    let mut content = vec![0; length.into()];
    stream.read_exact(&mut content).await?;
    postcard::from_bytes(&content).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_arrive_as_they_were_sent() {
        let (mut one, mut other) = tokio::io::duplex(10_000);
        let address = |number| OnionAddress::from_public_key([number; 32]);
        let repo = RepoId::parse(&"ab".repeat(32)).unwrap();
        for request in [
            Request::Join(address(1), address(2)),
            Request::Find(repo),
            Request::Announce(repo, address(3)),
        ] {
            send(&mut one, &request).await.unwrap();
            assert_eq!(receive::<Request>(&mut other).await.unwrap(), request);
        }
    }

    #[tokio::test]
    async fn long_cut_off_and_meaningless_messages_are_refused() {
        for bytes in [
            &(MAX_LENGTH + 1).to_be_bytes()[..],
            &[0, 5, 1],
            &[0, 1, 200],
            &[],
        ] {
            let mut bytes = bytes;
            assert!(receive::<Request>(&mut bytes).await.is_err());
        }
    }
}
