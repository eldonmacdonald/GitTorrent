//! What nodes say to each other. Over each connection, the node that opened it
//! sends requests, and the other one answers them in turn. Messages contain
//! nothing about the node or computer that sends them, apart from the version of
//! this protocol.

use std::fmt;
use std::io;
use std::time::Duration;

use gittorrent_core::chunks::{CHUNK_SIZE, Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{
    BadRecord, MAX_PATCH_RECORD, Patch, PatchId, Records, RepoId, State,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

/// Comes first in every message, before the length and the content.
pub const VERSION: u8 = 6;

const MAX_REQUEST: u32 = 1024;
const MAX_ANSWER: u32 = 16 * 1024 * 1024;

/// A chunk of the largest size, after one byte that says what the answer is and three
/// with the chunk's length. So nobody can make a node download a larger one.
const MAX_CHUNK_ANSWER: u32 = CHUNK_SIZE as u32 + 4;

/// The most addresses of other peers in one answer.
pub const MAX_PEERS: usize = 50;
/// Each address has 62 characters.
const MAX_PEERS_ANSWER: u32 = MAX_PEERS as u32 * 64;

/// The most that a repo's records can take up, so that they fit in an answer.
pub const MAX_RECORDS: usize = MAX_ANSWER as usize - 1024;
/// The same for a pack's manifest. It is enough for a pack of 128 GB.
pub const MAX_MANIFEST: usize = MAX_RECORDS;

/// The most patches that a node lists.
const MAX_PATCHES: usize = 100_000;
/// Each ID has 32 bytes. Before them comes what the answer is, and their number.
const MAX_PATCHES_ANSWER: u32 = MAX_PATCHES as u32 * 32 + 8;
/// Before the record comes what the answer is, and its length.
const MAX_PATCH_ANSWER: u32 = MAX_PATCH_RECORD as u32 + 8;

/// How long a peer can take to send a request, or to receive an answer.
const SERVE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Names the repo, so that someone who only finds an address can't learn
    /// what is there.
    Records(RepoId),
    /// Asks for the manifest of one of the repo's packs. Only those who have seen
    /// the repo's state know the ID.
    Manifest(PackId),
    /// Asks for one of a pack's chunks, counted from 0.
    Chunk(PackId, u32),
    /// Asks for the addresses of others who share the repo.
    Peers(RepoId),
    /// Tells that the repo can also be found at this address, which is usually the
    /// sender's own. Tor doesn't tell who opened a connection.
    Announce(RepoId, String),
    /// Offers something that the other side may not have. If it accepts, the two change
    /// roles: from then on, it sends the requests over this connection, until it has
    /// everything and closes it. So the one who offers something never has to say where
    /// it can be found.
    Offer(RepoId, Offered),
    /// Asks which patches the node has for the repo.
    Patches(RepoId),
    /// Asks for the signed record of one of them. Its pack is asked for like any other.
    Patch(PatchId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Offered {
    /// The state with this number, which is newer than the one that the other side may
    /// have.
    State(u64),
    Patch(PatchId),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Records(Records),
    UnknownRepo,
    /// What `Manifest::encode` returned.
    Manifest(Vec<u8>),
    Chunk(Vec<u8>),
    UnknownPack,
    /// Written as text, as in a URL. Nothing but onion addresses may be in it.
    Peers(Vec<String>),
    /// The answer to an announcement.
    Noted,
    /// Now the one who accepted an offer sends requests.
    Accepted,
    /// The offer isn't needed, or not now.
    Declined,
    Patches(Vec<PatchId>),
    /// What `Patch::sign` returned.
    Patch(Vec<u8>),
    UnknownPatch,
}

/// Where a node gets what it serves for one repo.
pub trait Source {
    fn records(&self) -> io::Result<Records>;

    /// Returns `None` if neither the repo nor one of its patches has such a pack.
    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>>;

    /// Returns `None` after the pack's last chunk, or if there is no such pack.
    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>>;

    /// The patches that this node has, of which at most `MAX_PATCHES` are sent.
    fn patches(&self) -> io::Result<Vec<PatchId>> {
        Ok(Vec::new())
    }

    /// The signed record of a patch, or `None` if this node doesn't have it.
    fn patch(&self, _patch: PatchId) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// The addresses of others who share the repo, of which at most `MAX_PEERS` are
    /// sent.
    fn peers(&self) -> Vec<String> {
        Vec::new()
    }

    /// Gets told that the repo can also be found at this address. Anyone can claim
    /// that.
    fn announced(&self, _peer: OnionAddress) {}
}

/// What a message has in it, which decides how long it can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    Request,
    Records,
    Manifest,
    Chunk,
    Peers,
    /// The answer to an announcement or an offer.
    Reply,
    Patches,
    Patch,
}

impl Content {
    fn max_length(self) -> u32 {
        match self {
            Self::Request => MAX_REQUEST,
            Self::Records | Self::Manifest => MAX_ANSWER,
            Self::Chunk => MAX_CHUNK_ANSWER,
            Self::Peers | Self::Reply => MAX_PEERS_ANSWER,
            Self::Patches => MAX_PATCHES_ANSWER,
            Self::Patch => MAX_PATCH_ANSWER,
        }
    }
}

/// Names the content and its limit.
impl fmt::Display for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mebibytes = MAX_ANSWER / 1024 / 1024;
        match self {
            Self::Request => write!(f, "a request over the limit of {MAX_REQUEST} bytes"),
            Self::Records => write!(f, "records over the limit of {mebibytes} MiB"),
            Self::Manifest => write!(f, "a manifest over the limit of {mebibytes} MiB"),
            Self::Chunk => write!(f, "a chunk over the limit of {} KiB", CHUNK_SIZE / 1024),
            Self::Peers => write!(f, "a list of peers over the limit of {MAX_PEERS}"),
            Self::Reply => write!(f, "a reply over the limit of {MAX_PEERS_ANSWER} bytes"),
            Self::Patches => write!(f, "a list of patches over the limit of {MAX_PATCHES}"),
            Self::Patch => write!(
                f,
                "a patch record over the limit of {MAX_PATCH_RECORD} bytes"
            ),
        }
    }
}

/// Why a peer didn't give a usable answer.
#[derive(Debug)]
pub enum Error {
    /// The connection failed, so trying again could help.
    Connection(io::Error),
    OtherVersion,
    /// Nothing of it is downloaded but its length, unless it is a short list with too many
    /// addresses.
    TooLong(Content),
    Malformed,
    UnknownRepo,
    UnknownPack,
    BadRecord(BadRecord),
    BadManifest,
    BadChunk,
    BadPeer,
    UnknownPatch,
    BadPatch,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(error) => write!(f, "the connection failed: {error}"),
            Self::OtherVersion => write!(
                f,
                "it uses another version of GitTorrent. Update to the newest one"
            ),
            // How long it was isn't said, or a peer could fill up the list of problems.
            Self::TooLong(content) => write!(f, "it offered {content}, which was refused"),
            Self::Malformed => write!(f, "its answer makes no sense"),
            Self::UnknownRepo => write!(
                f,
                "it doesn't have this repo. Check that the URL is complete and correct"
            ),
            Self::UnknownPack => write!(f, "it doesn't have everything in this repo"),
            Self::BadRecord(record) => write!(f, "{record}"),
            Self::BadManifest => write!(f, "a manifest doesn't match the repo's state"),
            Self::BadChunk => write!(f, "a chunk doesn't match its manifest"),
            Self::BadPeer => write!(
                f,
                "it sent an address of another peer that isn't an onion address"
            ),
            Self::UnknownPatch => write!(f, "it doesn't have a patch that it listed"),
            Self::BadPatch => write!(
                f,
                "it sent a patch that isn't a valid one for this repo, or that was changed after its author signed it"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Connection(error)
    }
}

/// Asks a peer for a repo's records, and checks that they are genuine. Returns
/// them with the state that they prove.
pub async fn request_records<S>(stream: &mut S, repo: RepoId) -> Result<(Records, State), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Records(repo)).await?;
    match receive_answer(stream, Content::Records).await? {
        Answer::Records(records) => match records.verify(repo) {
            Ok(state) => Ok((records, state)),
            Err(error) => Err(Error::BadRecord(error)),
        },
        _ => Err(Error::Malformed),
    }
}

/// Asks a peer for the manifest of a pack, and checks that it is the right one.
pub async fn request_manifest<S>(stream: &mut S, pack: PackId) -> Result<Manifest, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ask_for_manifest(stream, pack).await?;
    receive_manifest(stream, pack).await
}

/// Only asks for it. Then `receive_manifest` gets the answer, after those to everything
/// that was asked before.
pub async fn ask_for_manifest<S>(stream: &mut S, pack: PackId) -> Result<(), Error>
where
    S: AsyncWrite + Unpin,
{
    Ok(send(stream, &Request::Manifest(pack)).await?)
}

pub async fn receive_manifest<S>(stream: &mut S, pack: PackId) -> Result<Manifest, Error>
where
    S: AsyncRead + Unpin,
{
    match receive_answer(stream, Content::Manifest).await? {
        Answer::Manifest(bytes) => Manifest::decode(&bytes, pack).ok_or(Error::BadManifest),
        _ => Err(Error::Malformed),
    }
}

/// Asks a peer for the chunk at `index`. Then `receive_chunk` gets the answer, after those
/// to everything that was asked before.
pub async fn ask_for_chunk<S>(stream: &mut S, pack: PackId, index: usize) -> Result<(), Error>
where
    S: AsyncWrite + Unpin,
{
    let index = u32::try_from(index).map_err(io::Error::other)?;
    Ok(send(stream, &Request::Chunk(pack, index)).await?)
}

/// Waits for the chunk at `index`, and checks that it is the right one.
pub async fn receive_chunk<S>(
    stream: &mut S,
    manifest: &Manifest,
    index: usize,
) -> Result<Vec<u8>, Error>
where
    S: AsyncRead + Unpin,
{
    match receive_answer(stream, Content::Chunk).await? {
        Answer::Chunk(chunk) if manifest.matches(index, &chunk) => Ok(chunk),
        Answer::Chunk(_) => Err(Error::BadChunk),
        _ => Err(Error::Malformed),
    }
}

/// Asks a peer for the addresses of others who share the repo. If one of them isn't an
/// onion address, all are refused, because no honest peer sends that.
pub async fn request_peers<S>(stream: &mut S, repo: RepoId) -> Result<Vec<OnionAddress>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Peers(repo)).await?;
    match receive_answer(stream, Content::Peers).await? {
        Answer::Peers(peers) if peers.len() > MAX_PEERS => Err(Error::TooLong(Content::Peers)),
        Answer::Peers(peers) => {
            let peers = peers.iter().map(|peer| OnionAddress::parse(peer));
            peers.collect::<Option<_>>().ok_or(Error::BadPeer)
        }
        _ => Err(Error::Malformed),
    }
}

/// Tells a peer where else the repo can be found.
pub async fn announce<S>(stream: &mut S, repo: RepoId, peer: OnionAddress) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Announce(repo, peer.to_string())).await?;
    match receive_answer(stream, Content::Reply).await? {
        Answer::Noted => Ok(()),
        _ => Err(Error::Malformed),
    }
}

/// Asks a peer which patches it has for a repo.
pub async fn request_patches<S>(stream: &mut S, repo: RepoId) -> Result<Vec<PatchId>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Patches(repo)).await?;
    match receive_answer(stream, Content::Patches).await? {
        Answer::Patches(patches) => Ok(patches),
        _ => Err(Error::Malformed),
    }
}

/// Asks a peer for the record of a patch, and checks its signature. Returns it as it was
/// signed too. What is in its pack still has to be checked.
pub async fn request_patch<S>(
    stream: &mut S,
    repo: RepoId,
    id: PatchId,
) -> Result<(Vec<u8>, Patch), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Patch(id)).await?;
    match receive_answer(stream, Content::Patch).await? {
        Answer::Patch(signed) => {
            let patch = Patch::verify(&signed, repo).filter(|patch| patch.id() == id);
            let patch = patch.ok_or(Error::BadPatch)?;
            Ok((signed, patch))
        }
        _ => Err(Error::Malformed),
    }
}

/// Offers something to a peer. If this returns true, the peer wants it, so `serve` has to
/// answer its requests over the same connection.
pub async fn offer<S>(stream: &mut S, repo: RepoId, offered: Offered) -> Result<bool, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Offer(repo, offered)).await?;
    match receive_answer(stream, Content::Reply).await? {
        Answer::Accepted => Ok(true),
        Answer::Declined => Ok(false),
        _ => Err(Error::Malformed),
    }
}

/// Answers the offer that `serve` returned. After accepting it, this side sends the
/// requests.
pub async fn answer_offer<S>(stream: &mut S, accept: bool) -> Result<(), Error>
where
    S: AsyncWrite + Unpin,
{
    let answer = if accept {
        Answer::Accepted
    } else {
        Answer::Declined
    };
    send_in_time(stream, &answer).await
}

async fn receive_answer<S>(stream: &mut S, content: Content) -> Result<Answer, Error>
where
    S: AsyncRead + Unpin,
{
    match receive(stream, content).await? {
        Some(Answer::UnknownRepo) => Err(Error::UnknownRepo),
        Some(Answer::UnknownPack) => Err(Error::UnknownPack),
        Some(Answer::UnknownPatch) => Err(Error::UnknownPatch),
        Some(answer) => Ok(answer),
        None => Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
    }
}

/// Answers a peer that connected to the address of `repo`, until it closes the
/// connection. It learns nothing about this node's other repos. If the peer offers
/// something, this returns that, and `answer_offer` has to follow.
pub async fn serve<S>(
    stream: &mut S,
    repo: RepoId,
    source: &impl Source,
) -> Result<Option<Offered>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let request = match in_time(receive(stream, Content::Request)).await {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(None),
            Err(Error::OtherVersion) => {
                // This is all that nodes with any other version understand.
                stream.write_all(&[VERSION]).await?;
                stream.flush().await?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let answer = match request {
            Request::Records(wanted) if wanted == repo => Answer::Records(source.records()?),
            Request::Records(_) => Answer::UnknownRepo,
            Request::Manifest(pack) => match source.manifest(pack)? {
                Some(manifest) => Answer::Manifest(manifest.encode()),
                None => Answer::UnknownPack,
            },
            Request::Chunk(pack, index) => match source.chunk(pack, index as usize)? {
                Some(chunk) => Answer::Chunk(chunk),
                None => Answer::UnknownPack,
            },
            Request::Peers(wanted)
            | Request::Announce(wanted, _)
            | Request::Offer(wanted, _)
            | Request::Patches(wanted)
                if wanted != repo =>
            {
                Answer::UnknownRepo
            }
            Request::Patches(_) => {
                let mut patches = source.patches()?;
                patches.truncate(MAX_PATCHES);
                Answer::Patches(patches)
            }
            Request::Patch(patch) => match source.patch(patch)? {
                Some(signed) => Answer::Patch(signed),
                None => Answer::UnknownPatch,
            },
            Request::Peers(_) => {
                let mut peers = source.peers();
                peers.truncate(MAX_PEERS);
                Answer::Peers(peers)
            }
            Request::Announce(_, peer) => {
                source.announced(OnionAddress::parse(&peer).ok_or(Error::BadPeer)?);
                Answer::Noted
            }
            Request::Offer(_, offered) => return Ok(Some(offered)),
        };
        send_in_time(stream, &answer).await?;
    }
}

async fn send_in_time<S>(stream: &mut S, answer: &Answer) -> Result<(), Error>
where
    S: AsyncWrite + Unpin,
{
    in_time(async { Ok(send(stream, answer).await?) }).await
}

/// Fails if a peer takes too long, so that it can't keep a connection forever.
async fn in_time<T>(exchange: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    match timeout(SERVE_TIMEOUT, exchange).await {
        Ok(result) => result,
        Err(elapsed) => Err(Error::Connection(elapsed.into())),
    }
}

async fn send<S>(stream: &mut S, message: &impl Serialize) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let content = postcard::to_allocvec(message).map_err(io::Error::other)?;
    let length = u32::try_from(content.len()).map_err(io::Error::other)?;
    let header = [&[VERSION][..], &length.to_be_bytes()].concat();
    stream.write_all(&header).await?;
    stream.write_all(&content).await?;
    stream.flush().await
}

/// Returns `None` if the other side closed the connection instead.
async fn receive<S, T>(stream: &mut S, expected: Content) -> Result<Option<T>, Error>
where
    S: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut version = [0];
    if stream.read(&mut version).await? == 0 {
        return Ok(None);
    }
    if version != [VERSION] {
        return Err(Error::OtherVersion);
    }
    let length = stream.read_u32().await?;
    if length > expected.max_length() {
        return Err(Error::TooLong(expected));
    }
    // This takes up memory only for what really arrives.
    let mut content = Vec::new();
    stream.take(length.into()).read_to_end(&mut content).await?;
    if content.len() < length as usize {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    match postcard::take_from_bytes(&content) {
        Ok((message, [])) => Ok(Some(message)),
        _ => Err(Error::Malformed),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;
    use tokio::io::duplex;

    use super::*;

    static PACK: [u8; CHUNK_SIZE + 3] = [7; CHUNK_SIZE + 3];

    fn manifest() -> Manifest {
        Manifest::of(&PACK[..]).unwrap()
    }

    impl Source for Records {
        fn records(&self) -> io::Result<Records> {
            Ok(self.clone())
        }

        fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>> {
            Ok(Some(manifest()).filter(|manifest| manifest.id() == pack))
        }

        fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
            let chunk = PACK.chunks(CHUNK_SIZE).nth(index);
            Ok(chunk
                .filter(|_| manifest().id() == pack)
                .map(<[u8]>::to_owned))
        }
    }

    /// Has the pack `PACK`, which has two chunks.
    fn new_repo() -> (State, Records) {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: vec![manifest().id()],
        };
        let records = Records::new(&genesis, &state, &alice);
        (state, records)
    }

    /// Asks for `wanted` at the address of `repo`, over a connection that
    /// passes on only a few bytes at a time.
    async fn ask(wanted: RepoId, repo: RepoId, records: &Records) -> Result<State, Error> {
        let (mut client, mut server) = duplex(7);
        let serving = async {
            let result = serve(&mut server, repo, records).await;
            drop(server);
            result
        };
        let asking = async {
            let result = request_records(&mut client, wanted).await;
            drop(client);
            result.map(|(_, state)| state)
        };
        let (served, answer) = tokio::join!(serving, asking);
        served.unwrap();
        answer
    }

    /// Sends `message` to a node that serves a repo, and returns all it answers.
    async fn answer_to(message: &[u8]) -> (Result<Option<Offered>, Error>, Vec<u8>) {
        let (state, records) = new_repo();
        let (mut client, mut server) = duplex(1 << 20);
        client.write_all(message).await.unwrap();
        client.shutdown().await.unwrap();
        let served = serve(&mut server, state.repo, &records).await;
        drop(server);
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        (served, answer)
    }

    /// What a client makes of a peer that answers with `message`.
    async fn state_from(message: &[u8], repo: RepoId) -> Error {
        let (mut client, mut server) = duplex(1 << 20);
        server.write_all(message).await.unwrap();
        server.shutdown().await.unwrap();
        request_records(&mut client, repo).await.unwrap_err()
    }

    fn message(content: &impl Serialize) -> Vec<u8> {
        let content = postcard::to_allocvec(content).unwrap();
        let length = u32::try_from(content.len()).unwrap();
        [&[VERSION][..], &length.to_be_bytes(), &content].concat()
    }

    #[tokio::test]
    async fn a_peer_gets_the_state_of_the_repo_it_asks_for() {
        let (state, records) = new_repo();
        let answer = ask(state.repo, state.repo, &records).await;
        assert_eq!(answer.unwrap(), state);
    }

    #[tokio::test]
    async fn a_peer_that_asks_for_another_repo_learns_nothing() {
        let ((state, records), (other, _)) = (new_repo(), new_repo());
        let answer = ask(other.repo, state.repo, &records).await;
        assert!(matches!(answer, Err(Error::UnknownRepo)), "{answer:?}");

        let (_, answer) = answer_to(&message(&Request::Records(other.repo))).await;
        assert_eq!(answer, message(&Answer::UnknownRepo));
    }

    #[tokio::test]
    async fn records_of_another_repo_are_refused() {
        let ((state, _), (_, other)) = (new_repo(), new_repo());
        let answer = ask(state.repo, state.repo, &other).await;
        assert!(
            matches!(answer, Err(Error::BadRecord(BadRecord::Genesis))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn a_state_signed_by_someone_else_is_refused() {
        let ((state, mut records), (_, other)) = (new_repo(), new_repo());
        records.state = other.state;
        let answer = ask(state.repo, state.repo, &records).await;
        assert!(
            matches!(answer, Err(Error::BadRecord(BadRecord::State))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn one_connection_can_carry_a_whole_download() {
        let (state, records) = new_repo();
        // Passes on only a part of each chunk at a time.
        let (mut client, mut server) = duplex(10_000);
        let serving = serve(&mut server, state.repo, &records);
        let sent = &records;
        let asking = async move {
            let stream = &mut client;
            let (received, downloaded) = request_records(stream, state.repo).await?;
            assert_eq!(received, *sent);
            let pack = downloaded.packs[0];
            let manifest = request_manifest(stream, pack).await?;
            // The answers come in the order in which they were asked for.
            for index in [1, 0] {
                ask_for_chunk(stream, pack, index).await?;
            }
            ask_for_manifest(stream, pack).await?;
            for index in [1, 0] {
                let chunk = receive_chunk(stream, &manifest, index).await?;
                assert!(PACK.chunks(CHUNK_SIZE).nth(index) == Some(&chunk[..]));
            }
            assert_eq!(receive_manifest(stream, pack).await?, manifest);
            request_records(stream, state.repo).await
        };
        let (served, downloaded) = tokio::join!(serving, asking);
        served.unwrap();
        downloaded.unwrap();
    }

    #[tokio::test]
    async fn a_peer_without_the_pack_says_so() {
        let other = Manifest::of(&b"other"[..]).unwrap().id();
        for request in [
            Request::Manifest(other),
            Request::Chunk(other, 0),
            Request::Chunk(manifest().id(), 2),
            Request::Chunk(manifest().id(), u32::MAX),
        ] {
            let (served, answer) = answer_to(&message(&request)).await;
            assert!(served.is_ok(), "{request:?}: {served:?}");
            assert_eq!(answer, message(&Answer::UnknownPack), "{request:?}");
        }
    }

    /// What a client makes of a peer that answers with `message` when asked for
    /// the first chunk.
    async fn chunk_from(message: &[u8]) -> Error {
        let (mut client, mut server) = duplex(1 << 20);
        server.write_all(message).await.unwrap();
        server.shutdown().await.unwrap();
        let chunk = receive_chunk(&mut client, &manifest(), 0).await;
        chunk.unwrap_err()
    }

    #[tokio::test]
    async fn chunks_and_manifests_that_dont_match_are_refused() {
        let mut changed = PACK[..CHUNK_SIZE].to_owned();
        changed[9] ^= 1;
        for chunk in [changed, PACK[CHUNK_SIZE..].to_owned(), Vec::new()] {
            let error = chunk_from(&message(&Answer::Chunk(chunk))).await;
            assert!(matches!(error, Error::BadChunk), "{error:?}");
        }
        let error = chunk_from(&message(&Answer::UnknownPack)).await;
        assert!(matches!(error, Error::UnknownPack), "{error:?}");

        let other = Manifest::of(&b"other"[..]).unwrap();
        let (mut client, mut server) = duplex(1 << 20);
        let answer = message(&Answer::Manifest(other.encode()));
        server.write_all(&answer).await.unwrap();
        let error = request_manifest(&mut client, manifest().id()).await;
        assert!(matches!(error, Err(Error::BadManifest)), "{error:?}");
    }

    #[tokio::test]
    async fn what_is_too_large_is_refused_before_it_is_downloaded() {
        let chunk = message(&Answer::Chunk(vec![7; CHUNK_SIZE + 1]));
        let length = MAX_ANSWER + 1;
        let manifest = [&[VERSION][..], &length.to_be_bytes(), &[7; 1000]].concat();
        for (offer, reason) in [
            (
                chunk,
                "it offered a chunk over the limit of 256 KiB, which was refused",
            ),
            (
                manifest,
                "it offered a manifest over the limit of 16 MiB, which was refused",
            ),
        ] {
            let (mut client, mut server) = duplex(1 << 20);
            server.write_all(&offer).await.unwrap();
            drop(server);
            let error = if reason.contains("chunk") {
                receive_chunk(&mut client, &self::manifest(), 0).await.err()
            } else {
                let received = receive_manifest(&mut client, self::manifest().id()).await;
                received.err()
            };
            assert_eq!(error.unwrap().to_string(), reason);
            // Only the version and the length were taken from the connection.
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await.unwrap();
            assert!(rest == offer[5..], "{reason}");
        }

        // The largest that is allowed still arrives.
        let largest = vec![7; CHUNK_SIZE];
        let (mut client, mut server) = duplex(1 << 20);
        let answer = message(&Answer::Chunk(largest.clone()));
        server.write_all(&answer).await.unwrap();
        let received = receive_chunk(&mut client, &self::manifest(), 0).await;
        assert!(received.unwrap() == largest);
    }

    #[tokio::test]
    async fn nodes_recognize_another_version() {
        // Whatever follows the first byte could mean something else there.
        let (served, answer) = answer_to(&[VERSION + 1, 0xff, 0xff]).await;
        assert!(served.is_ok(), "{served:?}");
        assert_eq!(answer, [VERSION]);

        let (state, _) = new_repo();
        let error = state_from(&[VERSION + 1], state.repo).await;
        assert!(matches!(error, Error::OtherVersion), "{error:?}");
    }

    #[tokio::test]
    async fn requests_that_break_the_rules_get_no_answer() {
        let good = message(&Request::Records(new_repo().0.repo));
        let too_long = [&[VERSION][..], &(MAX_REQUEST + 1).to_be_bytes()].concat();
        let extra = message(&(Request::Records(new_repo().0.repo), 0u8));
        for bad in [&good[..1], &good[..good.len() - 1], &too_long, &extra] {
            let (served, answer) = answer_to(bad).await;
            assert!(served.is_err(), "{bad:?}");
            assert!(answer.is_empty(), "{bad:?}: {answer:?}");
        }
    }

    #[tokio::test]
    async fn answers_that_break_the_rules_are_refused() {
        let (state, records) = new_repo();
        let good = message(&Answer::Records(records));
        let error = state_from(&good[..good.len() - 1], state.repo).await;
        assert!(matches!(error, Error::Connection(_)), "{error:?}");

        let too_long = [&[VERSION][..], &(MAX_ANSWER + 1).to_be_bytes()].concat();
        let error = state_from(&too_long, state.repo).await;
        assert!(
            matches!(error, Error::TooLong(Content::Records)),
            "{error:?}"
        );

        let error = state_from(&message(&0xffu8), state.repo).await;
        assert!(matches!(error, Error::Malformed), "{error:?}");
    }

    /// Knows peers, and remembers what was announced.
    #[derive(Default)]
    struct Known {
        peers: Vec<String>,
        announced: Mutex<Vec<OnionAddress>>,
    }

    impl Source for Known {
        fn records(&self) -> io::Result<Records> {
            unreachable!()
        }

        fn manifest(&self, _: PackId) -> io::Result<Option<Manifest>> {
            unreachable!()
        }

        fn chunk(&self, _: PackId, _: usize) -> io::Result<Option<Vec<u8>>> {
            unreachable!()
        }

        fn peers(&self) -> Vec<String> {
            self.peers.clone()
        }

        fn announced(&self, peer: OnionAddress) {
            self.announced.lock().unwrap().push(peer);
        }
    }

    fn address(number: usize) -> OnionAddress {
        OnionAddress::from_public_key([u8::try_from(number).unwrap(); 32])
    }

    fn repo(name: &str) -> RepoId {
        RepoId::parse(&name.repeat(32)).unwrap()
    }

    /// Asks for the peers of `wanted` at the address of the repo `aa`.
    async fn peers_of(wanted: &str, known: &Known) -> Result<Vec<OnionAddress>, Error> {
        let (mut client, mut server) = duplex(64);
        let serving = async {
            let result = serve(&mut server, repo("aa"), known).await;
            drop(server);
            result
        };
        let asking = async {
            let result = request_peers(&mut client, repo(wanted)).await;
            drop(client);
            result
        };
        let (served, answer) = tokio::join!(serving, asking);
        assert_eq!(served.unwrap(), None);
        answer
    }

    #[tokio::test]
    async fn peers_are_given_only_for_the_repo_at_that_address() {
        let addresses: Vec<_> = (0..=MAX_PEERS).map(address).collect();
        let known = |count| Known {
            peers: addresses[..count].iter().map(|a| a.to_string()).collect(),
            ..Known::default()
        };
        for count in [0, 1, MAX_PEERS] {
            let answer = peers_of("aa", &known(count)).await.unwrap();
            assert_eq!(answer, addresses[..count]);
        }
        // The rest is left out, since the answer would be refused.
        let answer = peers_of("aa", &known(MAX_PEERS + 1)).await.unwrap();
        assert_eq!(answer, addresses[..MAX_PEERS]);

        let answer = peers_of("bb", &known(2)).await;
        assert!(matches!(answer, Err(Error::UnknownRepo)), "{answer:?}");
    }

    #[tokio::test]
    async fn an_address_that_isnt_an_onion_address_is_never_accepted() {
        for bad in [
            "192.0.2.1:9418",
            "192.0.2.1",
            "[2001:db8::1]:443",
            "a.b",
            "",
        ] {
            let known = Known {
                peers: vec![address(1).to_string(), bad.to_owned()],
                ..Known::default()
            };
            let answer = peers_of("aa", &known).await;
            assert!(matches!(answer, Err(Error::BadPeer)), "{bad}: {answer:?}");

            let (mut client, mut server) = duplex(1024);
            let announcement = Request::Announce(repo("aa"), bad.to_owned());
            client.write_all(&message(&announcement)).await.unwrap();
            let served = serve(&mut server, repo("aa"), &known).await;
            assert!(matches!(served, Err(Error::BadPeer)), "{bad}: {served:?}");
            assert_eq!(*known.announced.lock().unwrap(), []);
        }

        // Neither are too many of them.
        let peers = vec![String::new(); MAX_PEERS + 1];
        let (mut client, mut server) = duplex(1 << 20);
        let answer = message(&Answer::Peers(peers));
        server.write_all(&answer).await.unwrap();
        let answer = request_peers(&mut client, repo("aa")).await;
        assert!(
            matches!(answer, Err(Error::TooLong(Content::Peers))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn an_announcement_counts_only_for_the_repo_at_that_address() {
        let known = Known::default();
        let (mut client, mut server) = duplex(64);
        let asking = async {
            announce(&mut client, repo("aa"), address(1)).await.unwrap();
            let other = announce(&mut client, repo("bb"), address(2)).await;
            assert!(matches!(other, Err(Error::UnknownRepo)), "{other:?}");
            drop(client);
        };
        let (served, ()) = tokio::join!(serve(&mut server, repo("aa"), &known), asking);
        assert_eq!(served.unwrap(), None);
        assert_eq!(*known.announced.lock().unwrap(), [address(1)]);
    }

    #[tokio::test]
    async fn after_an_offer_is_accepted_the_other_side_asks() {
        let (state, records) = new_repo();
        let id = state.repo;
        let offered = Offered::State(state.number);
        for accepts in [true, false] {
            let (mut offering, mut receiving) = duplex(10_000);
            let offer = async {
                let accepted = offer(&mut offering, id, offered).await.unwrap();
                assert_eq!(accepted, accepts);
                if accepted {
                    let served = serve(&mut offering, id, &records).await;
                    assert_eq!(served.unwrap(), None);
                }
            };
            let receive = async {
                let received = serve(&mut receiving, id, &Known::default()).await;
                assert_eq!(received.unwrap(), Some(offered));
                answer_offer(&mut receiving, accepts).await.unwrap();
                if accepts {
                    let received = request_records(&mut receiving, id).await.unwrap();
                    assert_eq!(received, (records.clone(), state.clone()));
                    let manifest = request_manifest(&mut receiving, state.packs[0]).await;
                    assert_eq!(manifest.unwrap().len(), 2);
                }
                drop(receiving);
            };
            tokio::join!(offer, receive);
        }

        // At the address of another repo, it isn't even considered.
        let offer = Request::Offer(repo("bb"), Offered::State(9));
        let (served, answer) = answer_to(&message(&offer)).await;
        assert_eq!(served.unwrap(), None);
        assert_eq!(answer, message(&Answer::UnknownRepo));
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_cant_keep_a_connection_open_forever() {
        let (state, records) = new_repo();
        let (_client, mut server) = duplex(64);
        let served = serve(&mut server, state.repo, &records).await;
        assert!(matches!(served, Err(Error::Connection(_))), "{served:?}");
    }

    #[test]
    fn the_largest_contents_fit_in_an_answer() {
        let records = Records {
            genesis: vec![0; 64],
            membership: vec![0; 128],
            state: vec![0; MAX_RECORDS - 64 - 128],
        };
        let content = postcard::to_allocvec(&Answer::Records(records)).unwrap();
        assert!(content.len() <= MAX_ANSWER as usize);

        let manifest = Answer::Manifest(vec![0; MAX_MANIFEST]);
        let content = postcard::to_allocvec(&manifest).unwrap();
        assert!(content.len() <= MAX_ANSWER as usize);

        let peers = Answer::Peers(vec![address(1).to_string(); MAX_PEERS]);
        let content = postcard::to_allocvec(&peers).unwrap();
        assert!(content.len() <= MAX_PEERS_ANSWER as usize);
        let announcement = Request::Announce(repo("aa"), address(1).to_string());
        let content = postcard::to_allocvec(&announcement).unwrap();
        assert!(content.len() <= MAX_REQUEST as usize);

        let chunk = Answer::Chunk(vec![0; CHUNK_SIZE]);
        let content = postcard::to_allocvec(&chunk).unwrap();
        // Not even one more byte fits.
        assert_eq!(content.len(), MAX_CHUNK_ANSWER as usize);
    }

    /// Has these patches.
    struct Patches(Vec<(PatchId, Vec<u8>)>);

    impl Source for Patches {
        fn records(&self) -> io::Result<Records> {
            unreachable!()
        }

        fn manifest(&self, _: PackId) -> io::Result<Option<Manifest>> {
            unreachable!()
        }

        fn chunk(&self, _: PackId, _: usize) -> io::Result<Option<Vec<u8>>> {
            unreachable!()
        }

        fn patches(&self) -> io::Result<Vec<PatchId>> {
            Ok(self.0.iter().map(|(id, _)| *id).collect())
        }

        fn patch(&self, id: PatchId) -> io::Result<Option<Vec<u8>>> {
            let found = self.0.iter().find(|(patch, _)| *patch == id);
            Ok(found.map(|(_, signed)| signed.clone()))
        }
    }

    /// A patch for this repo with this title.
    fn patch(repo: RepoId, title: &str) -> (PatchId, Vec<u8>) {
        let bob = Identity::generate(Nickname::parse("bob").unwrap()).unwrap();
        let patch = Patch {
            repo,
            author: bob.public_key(),
            random: [1; 32],
            revision: 1,
            nickname: "bob".to_owned(),
            title: title.to_owned(),
            day: 20_000,
            base: Vec::new(),
            head: "a".repeat(40),
            pack: manifest().id(),
        };
        (patch.id(), patch.sign(&bob))
    }

    #[tokio::test]
    async fn a_peer_gets_the_patches_that_a_node_lists() {
        let here = repo("aa");
        let (good, other) = (patch(here, "good"), patch(repo("bb"), "other repo"));
        let mut changed = patch(here, "changed");
        *changed.1.last_mut().unwrap() ^= 1;
        let swapped = (patch(here, "swapped").0, good.1.clone());
        let source = Patches(vec![good.clone(), other, changed, swapped]);
        let listed = source.patches().unwrap();

        let (mut client, mut server) = duplex(64);
        let asking = async {
            let stream = &mut client;
            assert_eq!(request_patches(stream, here).await.unwrap(), listed);
            let (signed, patch) = request_patch(stream, here, good.0).await.unwrap();
            assert_eq!(signed, good.1);
            assert_eq!(patch.title, "good");
            for &bad in &listed[1..] {
                let answer = request_patch(stream, here, bad).await;
                assert!(matches!(answer, Err(Error::BadPatch)), "{answer:?}");
            }
            let missing = patch_id_of_nothing();
            let answer = request_patch(stream, here, missing).await;
            assert!(matches!(answer, Err(Error::UnknownPatch)), "{answer:?}");
            let answer = request_patches(stream, repo("bb")).await;
            assert!(matches!(answer, Err(Error::UnknownRepo)), "{answer:?}");
            drop(client);
        };
        let (served, ()) = tokio::join!(serve(&mut server, here, &source), asking);
        assert_eq!(served.unwrap(), None);
    }

    fn patch_id_of_nothing() -> PatchId {
        PatchId::parse(&"cc".repeat(32)).unwrap()
    }

    #[test]
    fn the_largest_patches_fit_in_an_answer() {
        let signed = Answer::Patch(vec![0; MAX_PATCH_RECORD]);
        let content = postcard::to_allocvec(&signed).unwrap();
        assert!(content.len() <= MAX_PATCH_ANSWER as usize);
        let patches = Answer::Patches(vec![patch_id_of_nothing(); MAX_PATCHES]);
        let content = postcard::to_allocvec(&patches).unwrap();
        assert!(content.len() <= MAX_PATCHES_ANSWER as usize);
    }
}
