//! What nodes say to each other. Over each connection, the node that opened it
//! sends requests, and the other one answers them in turn. Messages contain
//! nothing about the node or computer that sends them, apart from the version of
//! this protocol.

use std::fmt;
use std::io;
use std::time::Duration;

use gittorrent_core::chunks::{CHUNK_SIZE, Manifest, PackId};
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{BadRecord, Records, RepoId, State};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

/// Comes first in every message, before the length and the content.
pub const VERSION: u8 = 4;

const MAX_REQUEST: u32 = 1024;
const MAX_ANSWER: u32 = 16 * 1024 * 1024;

const MAX_CHUNK_ANSWER: u32 = CHUNK_SIZE as u32 + 1024;

/// The most addresses of other peers in one answer.
pub const MAX_PEERS: usize = 50;
/// Each address has 62 characters.
const MAX_PEERS_ANSWER: u32 = MAX_PEERS as u32 * 64;

/// The most that a repo's records can take up, so that they fit in an answer.
pub const MAX_RECORDS: usize = MAX_ANSWER as usize - 1024;
/// The same for a pack's manifest. It is enough for a pack of 128 GB.
pub const MAX_MANIFEST: usize = MAX_RECORDS;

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
    /// Asks for all of a pack's chunks from this one on, counted from 0. Each
    /// comes in its own answer.
    Chunks(PackId, u32),
    /// Asks for the addresses of others who share the repo.
    Peers(RepoId),
    /// Tells that the repo can also be found at this address, which is usually the
    /// sender's own. Tor doesn't tell who opened a connection.
    Announce(RepoId, String),
    /// Offers the state with this number, which is newer than the one that the other
    /// side may have. If it accepts, the two change roles: from then on, it sends the
    /// requests over this connection, until it has everything and closes it. So the
    /// one who offers something never has to say where it can be found.
    Offer(RepoId, u64),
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
}

/// Where a node gets what it serves for one repo.
pub trait Source {
    fn records(&self) -> io::Result<Records>;

    /// Returns `None` if the repo has no such pack.
    fn manifest(&self, pack: PackId) -> io::Result<Option<Manifest>>;

    /// Returns `None` after the pack's last chunk, or if the repo has no such
    /// pack.
    fn chunk(&self, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>>;

    /// The addresses of others who share the repo, of which at most `MAX_PEERS` are
    /// sent.
    fn peers(&self) -> Vec<String> {
        Vec::new()
    }

    /// Gets told that the repo can also be found at this address. Anyone can claim
    /// that.
    fn announced(&self, _peer: OnionAddress) {}
}

/// Why a peer didn't give a usable answer.
#[derive(Debug)]
pub enum Error {
    /// The connection failed, so trying again could help.
    Connection(io::Error),
    OtherVersion,
    TooLong,
    Malformed,
    UnknownRepo,
    UnknownPack,
    BadRecord(BadRecord),
    BadManifest,
    BadChunk,
    BadPeer,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(error) => write!(f, "the connection failed: {error}"),
            Self::OtherVersion => write!(
                f,
                "it uses another version of GitTorrent. Update to the newest one"
            ),
            Self::TooLong => write!(f, "its answer is too long"),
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
    match receive_answer(stream, MAX_ANSWER).await? {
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
    send(stream, &Request::Manifest(pack)).await?;
    match receive_answer(stream, MAX_ANSWER).await? {
        Answer::Manifest(bytes) => Manifest::decode(&bytes, pack).ok_or(Error::BadManifest),
        _ => Err(Error::Malformed),
    }
}

/// Asks a peer for all chunks of a pack from the one at `first` on. Then
/// `receive_chunk` gets each of them, and nothing else can be asked before.
pub async fn request_chunks<S>(stream: &mut S, pack: PackId, first: usize) -> Result<(), Error>
where
    S: AsyncWrite + Unpin,
{
    let first = u32::try_from(first).map_err(io::Error::other)?;
    Ok(send(stream, &Request::Chunks(pack, first)).await?)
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
    match receive_answer(stream, MAX_CHUNK_ANSWER).await? {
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
    match receive_answer(stream, MAX_PEERS_ANSWER).await? {
        Answer::Peers(peers) if peers.len() > MAX_PEERS => Err(Error::TooLong),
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
    match receive_answer(stream, MAX_PEERS_ANSWER).await? {
        Answer::Noted => Ok(()),
        _ => Err(Error::Malformed),
    }
}

/// Offers a peer the state with this number. If this returns true, the peer wants it,
/// so `serve` has to answer its requests over the same connection.
pub async fn offer<S>(stream: &mut S, repo: RepoId, number: u64) -> Result<bool, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, &Request::Offer(repo, number)).await?;
    match receive_answer(stream, MAX_PEERS_ANSWER).await? {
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

async fn receive_answer<S>(stream: &mut S, max_length: u32) -> Result<Answer, Error>
where
    S: AsyncRead + Unpin,
{
    match receive(stream, max_length).await? {
        Some(Answer::UnknownRepo) => Err(Error::UnknownRepo),
        Some(Answer::UnknownPack) => Err(Error::UnknownPack),
        Some(answer) => Ok(answer),
        None => Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
    }
}

/// Answers a peer that connected to the address of `repo`, until it closes the
/// connection. It learns nothing about this node's other repos. If the peer offers a
/// state, this returns its number, and `answer_offer` has to follow.
pub async fn serve<S>(
    stream: &mut S,
    repo: RepoId,
    source: &impl Source,
) -> Result<Option<u64>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let request = match in_time(receive(stream, MAX_REQUEST)).await {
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
            Request::Chunks(pack, first) => {
                let mut index = first as usize;
                while let Some(chunk) = source.chunk(pack, index)? {
                    send_in_time(stream, &Answer::Chunk(chunk)).await?;
                    index += 1;
                }
                if index > first as usize {
                    continue;
                }
                Answer::UnknownPack
            }
            Request::Peers(wanted) | Request::Announce(wanted, _) | Request::Offer(wanted, _)
                if wanted != repo =>
            {
                Answer::UnknownRepo
            }
            Request::Peers(_) => {
                let mut peers = source.peers();
                peers.truncate(MAX_PEERS);
                Answer::Peers(peers)
            }
            Request::Announce(_, peer) => {
                source.announced(OnionAddress::parse(&peer).ok_or(Error::BadPeer)?);
                Answer::Noted
            }
            Request::Offer(_, number) => return Ok(Some(number)),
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
async fn receive<S, T>(stream: &mut S, max_length: u32) -> Result<Option<T>, Error>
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
    if length > max_length {
        return Err(Error::TooLong);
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
    async fn answer_to(message: &[u8]) -> (Result<Option<u64>, Error>, Vec<u8>) {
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
            for first in [0, 1] {
                request_chunks(stream, pack, first).await?;
                for index in first..manifest.len() {
                    let chunk = receive_chunk(stream, &manifest, index).await?;
                    assert!(PACK.chunks(CHUNK_SIZE).nth(index) == Some(&chunk[..]));
                }
            }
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
            Request::Chunks(other, 0),
            Request::Chunks(manifest().id(), 2),
            Request::Chunks(manifest().id(), u32::MAX),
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
        // Refused before it is downloaded.
        let too_long = [&[VERSION][..], &(MAX_CHUNK_ANSWER + 1).to_be_bytes()].concat();
        let error = chunk_from(&too_long).await;
        assert!(matches!(error, Error::TooLong), "{error:?}");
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
        assert!(matches!(error, Error::TooLong), "{error:?}");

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
        assert!(matches!(answer, Err(Error::TooLong)), "{answer:?}");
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
        for accepts in [true, false] {
            let (mut offering, mut receiving) = duplex(10_000);
            let offer = async {
                let accepted = offer(&mut offering, id, state.number).await.unwrap();
                assert_eq!(accepted, accepts);
                if accepted {
                    let served = serve(&mut offering, id, &records).await;
                    assert_eq!(served.unwrap(), None);
                }
            };
            let receive = async {
                let number = serve(&mut receiving, id, &Known::default()).await;
                assert_eq!(number.unwrap(), Some(state.number));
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
        let (served, answer) = answer_to(&message(&Request::Offer(repo("bb"), 9))).await;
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
        assert!(content.len() <= MAX_CHUNK_ANSWER as usize);
    }
}
