//! The repos that this node has, each in a folder named after its ID.

use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::chunks::{CHUNK_SIZE, Manifest, PackId, read_chunk};
use crate::files::{create_private_dir, describe, write_private};
use crate::onion::OnionAddress;
use crate::records::{Records, RepoId, State};

const GENESIS_FILE: &str = "genesis";
const MEMBERSHIP_FILE: &str = "membership";
const STATE_FILE: &str = "state";
/// Has the address where this node serves the repo, once it has one.
const ADDRESS_FILE: &str = "address";
/// Lists those that this node got the repo from. It is empty or missing if this
/// node publishes the repo.
const PEERS_FILE: &str = "peers";
/// Has two files for each pack, named after its ID.
const PACKS_DIR: &str = "packs";

pub struct Store {
    repos: PathBuf,
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            repos: data_dir.join("repos"),
        }
    }

    fn dir(&self, id: RepoId) -> PathBuf {
        self.repos.join(id.to_string())
    }

    /// Saves the repo `id`, which this node doesn't have yet, given its records,
    /// every pack that its state lists, and the peers that it came from. Without
    /// any, this node publishes the repo.
    pub fn add(
        &self,
        id: RepoId,
        records: &Records,
        packs: &mut [(Manifest, File)],
        peers: &[OnionAddress],
    ) -> io::Result<()> {
        let dir = self.dir(id);
        self.write_new(&dir, records, packs, peers)
            .map_err(|e| describe(e, "can't save the repo in", &dir))
    }

    fn write_new(
        &self,
        dir: &Path,
        records: &Records,
        new_packs: &mut [(Manifest, File)],
        peers: &[OnionAddress],
    ) -> io::Result<()> {
        create_private_dir(&self.repos)?;
        // Moving the folder into place once it is complete means a crash can't
        // leave half a repo behind.
        let temp = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&self.repos)?;
        let packs = temp.path().join(PACKS_DIR);
        create_private_dir(&packs)?;
        for (manifest, pack) in new_packs {
            save_pack(&packs, manifest, pack)?;
        }
        for (name, contents) in [
            (GENESIS_FILE, &records.genesis),
            (MEMBERSHIP_FILE, &records.membership),
            (STATE_FILE, &records.state),
            (PEERS_FILE, &encode_peers(peers)),
        ] {
            let mut file = File::create_new(temp.path().join(name))?;
            file.write_all(contents)?;
            file.sync_all()?;
        }
        File::open(temp.path())?.sync_all()?;
        fs::rename(temp.path(), dir)?;
        File::open(&self.repos)?.sync_all()
    }

    /// Replaces the state of a repo whose records are `old`, after saving the packs
    /// that only the new state lists. If the repo has other records by now, this
    /// changes nothing and returns false.
    pub fn update(
        &self,
        id: RepoId,
        old: &Records,
        state: Vec<u8>,
        packs: &mut [(Manifest, File)],
    ) -> io::Result<bool> {
        let new = Records {
            state,
            ..old.clone()
        };
        new.verify(id).map_err(io::Error::other)?;
        let dir = self.dir(id);
        let update = || {
            // Two pushes at the same time could otherwise both replace the same
            // state.
            let _lock = self.lock(id)?;
            if self.records(id)?.as_ref() != Some(old) {
                return Ok(false);
            }
            // Until the state lists the packs, nobody asks for them. So a crash at
            // any point leaves either the old state or the new one.
            for (manifest, pack) in packs {
                save_pack(&dir.join(PACKS_DIR), manifest, pack)?;
            }
            write_private(&dir.join(STATE_FILE), &new.state)?;
            Ok(true)
        };
        update().map_err(|e| describe(e, "can't save the changes in", &dir))
    }

    /// Keeps others from changing a repo until the returned folder is closed.
    fn lock(&self, id: RepoId) -> io::Result<File> {
        let folder = File::open(self.dir(id))?;
        folder.lock()?;
        Ok(folder)
    }

    /// Deletes everything stored for a repo.
    pub fn remove(&self, id: RepoId) -> io::Result<()> {
        let dir = self.dir(id);
        fs::remove_dir_all(&dir).map_err(|e| describe(e, "can't delete", &dir))
    }

    /// Remembers where this node serves a repo, for when the daemon isn't running.
    pub fn set_address(&self, id: RepoId, address: OnionAddress) -> io::Result<()> {
        if matches!(self.address(id), Ok(Some(saved)) if saved == address) {
            return Ok(());
        }
        let path = self.dir(id).join(ADDRESS_FILE);
        write_private(&path, address.to_string().as_bytes())
            .map_err(|e| describe(e, "can't write", &path))
    }

    /// Returns `None` if this node has never served the repo.
    pub fn address(&self, id: RepoId) -> io::Result<Option<OnionAddress>> {
        let path = self.dir(id).join(ADDRESS_FILE);
        let Some(address) = if_found(fs::read(&path), &path)? else {
            return Ok(None);
        };
        let address = std::str::from_utf8(&address).ok();
        match address.and_then(OnionAddress::parse) {
            Some(address) => Ok(Some(address)),
            None => Err(self.damaged(id)),
        }
    }

    /// Lists those that this node got a repo from. There are none if this node
    /// publishes the repo itself, or doesn't have it.
    pub fn peers(&self, id: RepoId) -> io::Result<Vec<OnionAddress>> {
        let path = self.dir(id).join(PEERS_FILE);
        let peers = if_found(fs::read(&path), &path)?.unwrap_or_default();
        let peers = std::str::from_utf8(&peers).ok();
        peers
            .and_then(|peers| peers.lines().map(OnionAddress::parse).collect())
            .ok_or_else(|| self.damaged(id))
    }

    /// Remembers whom this node got a repo from last, unless it publishes the repo.
    pub fn replace_peers(&self, id: RepoId, peers: &[OnionAddress]) -> io::Result<()> {
        self.change_peers(id, |old| !old.is_empty() && old != peers, peers)
    }

    /// Remembers that this node publishes a repo, which it may have got from others.
    pub fn set_published(&self, id: RepoId) -> io::Result<()> {
        self.change_peers(id, |old| !old.is_empty(), &[])
    }

    fn change_peers(
        &self,
        id: RepoId,
        should_change: impl Fn(&[OnionAddress]) -> bool,
        new: &[OnionAddress],
    ) -> io::Result<()> {
        let path = self.dir(id).join(PEERS_FILE);
        let describe = |e| describe(e, "can't write", &path);
        // A fetch could otherwise undo what a push at the same time remembered.
        let _lock = self.lock(id).map_err(describe)?;
        if should_change(&self.peers(id)?) {
            write_private(&path, &encode_peers(new)).map_err(describe)?;
        }
        Ok(())
    }

    /// Lists the repos that this node has.
    pub fn repos(&self) -> io::Result<Vec<RepoId>> {
        let describe = |e| describe(e, "can't read", &self.repos);
        let entries = match fs::read_dir(&self.repos) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(describe(e)),
        };
        let mut repos = Vec::new();
        for entry in entries {
            // Anything else is a temporary folder that a crash left behind.
            let name = entry.map_err(describe)?.file_name();
            repos.extend(name.to_str().and_then(RepoId::parse));
        }
        Ok(repos)
    }

    /// Reads and checks a repo's state, or returns `None` if this node doesn't
    /// have the repo.
    pub fn state(&self, id: RepoId) -> io::Result<Option<State>> {
        Ok(self.load(id)?.map(|(_, state)| state))
    }

    /// Like `state`, but returns the records that prove it.
    pub fn records(&self, id: RepoId) -> io::Result<Option<Records>> {
        Ok(self.load(id)?.map(|(records, _)| records))
    }

    fn load(&self, id: RepoId) -> io::Result<Option<(Records, State)>> {
        let dir = self.dir(id);
        if !dir
            .try_exists()
            .map_err(|e| describe(e, "can't read", &dir))?
        {
            return Ok(None);
        }
        let read = |name| {
            let path = dir.join(name);
            fs::read(&path).map_err(|e| describe(e, "can't read", &path))
        };
        let records = Records {
            genesis: read(GENESIS_FILE)?,
            membership: read(MEMBERSHIP_FILE)?,
            state: read(STATE_FILE)?,
        };
        match records.verify(id) {
            Ok(state) => Ok(Some((records, state))),
            Err(_) => Err(self.damaged(id)),
        }
    }

    /// Reads and checks the manifest of a repo's pack, or returns `None` if this
    /// node doesn't have it.
    pub fn manifest(&self, repo: RepoId, pack: PackId) -> io::Result<Option<Manifest>> {
        let path = manifest_path(&self.dir(repo).join(PACKS_DIR), pack);
        let Some(bytes) = if_found(fs::read(&path), &path)? else {
            return Ok(None);
        };
        match Manifest::decode(&bytes, pack) {
            Some(manifest) => Ok(Some(manifest)),
            None => Err(self.damaged(repo)),
        }
    }

    /// Reads one chunk of a repo's pack, or returns `None` if the pack ends
    /// before it or this node doesn't have it. It isn't checked, because whoever
    /// gets it has to do that anyway.
    pub fn chunk(&self, repo: RepoId, pack: PackId, index: usize) -> io::Result<Option<Vec<u8>>> {
        let path = pack_path(&self.dir(repo).join(PACKS_DIR), pack);
        let Some(mut file) = if_found(File::open(&path), &path)? else {
            return Ok(None);
        };
        let start = index as u64 * CHUNK_SIZE as u64;
        let chunk = file
            .seek(SeekFrom::Start(start))
            .and_then(|_| read_chunk(file))
            .map_err(|e| describe(e, "can't read", &path))?;
        Ok(Some(chunk).filter(|chunk| !chunk.is_empty()))
    }

    /// The error for a repo whose files don't match its ID.
    pub fn damaged(&self, id: RepoId) -> io::Error {
        let dir = self.dir(id);
        // This file could be what is damaged.
        let is_from_others = fs::read(dir.join(PEERS_FILE)).is_ok_and(|peers| !peers.is_empty());
        let advice = if is_from_others {
            "Move that folder elsewhere, then clone the repo again"
        } else {
            "To start over with a new repo ID, move that folder elsewhere first"
        };
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{} is damaged. {advice}", dir.display()),
        )
    }
}

/// Writes one address on each line.
fn encode_peers(peers: &[OnionAddress]) -> Vec<u8> {
    let lines = peers.iter().map(|peer| format!("{peer}\n"));
    lines.collect::<String>().into_bytes()
}

/// Copies a pack into the folder `packs`, even if it is already there.
fn save_pack(packs: &Path, manifest: &Manifest, pack: &mut File) -> io::Result<()> {
    let mut copy = NamedTempFile::new_in(packs)?;
    pack.rewind()?;
    io::copy(pack, &mut copy)?;
    copy.as_file().sync_all()?;
    copy.persist(pack_path(packs, manifest.id()))?;
    write_private(&manifest_path(packs, manifest.id()), &manifest.encode())
}

fn pack_path(packs: &Path, id: PackId) -> PathBuf {
    packs.join(format!("{id}.pack"))
}

fn manifest_path(packs: &Path, id: PackId) -> PathBuf {
    packs.join(format!("{id}.manifest"))
}

fn if_found<T>(result: io::Result<T>, path: &Path) -> io::Result<Option<T>> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(describe(e, "can't read", path)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;

    use super::*;
    use crate::identity::{Identity, Nickname};
    use crate::records::Genesis;

    /// Has two chunks, the second of which is short.
    static PACK: [u8; CHUNK_SIZE + 3] = [7; CHUNK_SIZE + 3];

    /// A store with one repo in it.
    fn store_with_repo() -> (TempDir, Store, State) {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let state = add_repo(&store);
        (data_dir, store, state)
    }

    fn identity() -> Identity {
        Identity::generate(Nickname::parse("alice").unwrap()).unwrap()
    }

    fn file(contents: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(contents).unwrap();
        file
    }

    fn add_repo(store: &Store) -> State {
        add_repo_of(store, &identity())
    }

    fn add_repo_of(store: &Store, alice: &Identity) -> State {
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let manifest = Manifest::of(&PACK[..]).unwrap();
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: vec![manifest.id()],
        };
        let records = Records::new(&genesis, &state, alice);
        let mut packs = [(manifest, file(&PACK))];
        store.add(state.repo, &records, &mut packs, &[]).unwrap();
        state
    }

    #[test]
    fn loads_what_was_added() {
        let (_data_dir, store, state) = store_with_repo();
        let records = store.records(state.repo).unwrap().unwrap();
        assert_eq!(records.verify(state.repo).as_ref(), Ok(&state));
        assert_eq!(store.state(state.repo).unwrap(), Some(state));
        // Nothing else is left over, such as the temporary folder.
        assert_eq!(fs::read_dir(&store.repos).unwrap().count(), 1);
    }

    #[test]
    fn loads_a_pack_in_chunks() {
        let (_data_dir, store, state) = store_with_repo();
        let (repo, pack) = (state.repo, state.packs[0]);
        let manifest = store.manifest(repo, pack).unwrap().unwrap();
        assert_eq!(manifest, Manifest::of(&PACK[..]).unwrap());
        let chunk = |index| store.chunk(repo, pack, index).unwrap();
        assert_eq!(chunk(0).unwrap(), PACK[..CHUNK_SIZE]);
        assert_eq!(chunk(1).unwrap(), PACK[CHUNK_SIZE..]);
        assert_eq!(chunk(2), None);
        assert_eq!(chunk(u32::MAX as usize), None);
    }

    #[test]
    fn a_repo_can_be_added_with_several_packs_but_only_once() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let mut state = add_repo_of(&Store::new(&data_dir.path().join("other")), &alice);
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        state.repo = genesis.id();
        let contents = [&b"one"[..], b"two"];
        let mut packs = contents.map(|pack| (Manifest::of(pack).unwrap(), file(pack)));
        state.packs = packs.iter().map(|(manifest, _)| manifest.id()).collect();
        let records = Records::new(&genesis, &state, &alice);
        store.add(state.repo, &records, &mut packs, &[]).unwrap();
        for (&pack, contents) in state.packs.iter().zip(contents) {
            let chunk = store.chunk(state.repo, pack, 0).unwrap();
            assert_eq!(chunk.unwrap(), contents);
            assert!(store.manifest(state.repo, pack).unwrap().is_some());
        }

        // Such as when two pushes do this at the same time.
        state.number = 2;
        let newer = Records::new(&genesis, &state, &alice);
        assert!(store.add(state.repo, &newer, &mut packs, &[]).is_err());
        assert_eq!(store.records(state.repo).unwrap(), Some(records));
        assert_eq!(fs::read_dir(&store.repos).unwrap().count(), 1);
    }

    #[test]
    fn an_update_replaces_the_state_and_adds_its_packs() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let first = add_repo_of(&store, &alice);
        let (id, old) = (first.repo, store.records(first.repo).unwrap().unwrap());

        // Such as when a reader missed a state in between.
        let contents = [&b"new"[..], b"newer"];
        let mut new = contents.map(|pack| (Manifest::of(pack).unwrap(), file(pack)));
        let mut second = first.clone();
        second.number = 3;
        second
            .packs
            .extend(new.each_ref().map(|(manifest, _)| manifest.id()));
        let signed = second.sign(&alice);
        // A push that crashed could have left the same pack behind.
        let packs = store.dir(id).join(PACKS_DIR);
        fs::write(pack_path(&packs, second.packs[1]), "ne").unwrap();
        assert!(store.update(id, &old, signed, &mut new).unwrap());
        assert_eq!(store.state(id).unwrap(), Some(second.clone()));
        let chunk = |pack| store.chunk(id, pack, 0).unwrap();
        for ((manifest, _), contents) in new.into_iter().zip(contents) {
            assert_eq!(chunk(manifest.id()).unwrap(), contents);
            let saved = store.manifest(id, manifest.id()).unwrap();
            assert_eq!(saved, Some(manifest));
        }
        assert_eq!(chunk(second.packs[0]).unwrap(), PACK[..CHUNK_SIZE]);
        // Two files for each pack, and nothing temporary.
        assert_eq!(fs::read_dir(packs).unwrap().count(), 6);

        // Such as after a branch was deleted.
        let old = store.records(id).unwrap().unwrap();
        let mut third = second;
        third.number = 4;
        let signed = third.sign(&alice);
        assert!(store.update(id, &old, signed, &mut []).unwrap());
        assert_eq!(store.state(id).unwrap(), Some(third));
    }

    #[test]
    fn only_one_of_several_updates_at_the_same_time_wins() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let mut state = add_repo_of(&store, &alice);
        let old = store.records(state.repo).unwrap().unwrap();
        state.number = 2;
        let update = |hash: &str| {
            let mut state = state.clone();
            let main = state.default_branch.clone();
            state.refs.insert(main, hash.repeat(40));
            let updated = store.update(state.repo, &old, state.sign(&alice), &mut []);
            updated.unwrap().then_some(state)
        };
        let winners: Vec<_> = std::thread::scope(|scope| {
            let update = &update;
            let all = ["b", "c", "d", "e"].map(|hash| scope.spawn(move || update(hash)));
            all.into_iter().filter_map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(winners.len(), 1);
        assert_eq!(store.state(state.repo).unwrap(), winners.into_iter().next());
    }

    #[test]
    fn an_update_that_isnt_genuine_changes_nothing() {
        let (_data_dir, store, state) = store_with_repo();
        let old = store.records(state.repo).unwrap().unwrap();
        let mut forged = state.clone();
        forged.number = 2;
        let manifest = Manifest::of(&b"new"[..]).unwrap();
        let id = manifest.id();
        let signed = forged.sign(&identity());
        let mut packs = [(manifest, file(b"new"))];
        let updated = store.update(state.repo, &old, signed, &mut packs);
        assert!(updated.is_err());
        assert_eq!(store.records(state.repo).unwrap(), Some(old));
        assert_eq!(store.manifest(state.repo, id).unwrap(), None);
    }

    #[test]
    fn has_no_pack_that_the_repo_doesnt_have() {
        let (_data_dir, store, state) = store_with_repo();
        let unknown_pack = Manifest::of(&b"other"[..]).unwrap().id();
        let unknown_repo = Genesis::generate(identity().public_key());
        for (repo, pack) in [
            (state.repo, unknown_pack),
            (unknown_repo.unwrap().id(), state.packs[0]),
        ] {
            assert_eq!(store.manifest(repo, pack).unwrap(), None);
            assert_eq!(store.chunk(repo, pack, 0).unwrap(), None);
        }
    }

    #[test]
    fn has_no_state_for_an_unknown_repo() {
        let (_data_dir, _, state) = store_with_repo();
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(Store::new(empty.path()).state(state.repo).unwrap(), None);
    }

    #[test]
    fn remembers_the_address_of_a_repo() {
        let (_data_dir, store, state) = store_with_repo();
        assert_eq!(store.address(state.repo).unwrap(), None);
        for key in [1, 1, 2] {
            let address = OnionAddress::from_public_key([key; 32]);
            store.set_address(state.repo, address).unwrap();
            assert_eq!(store.address(state.repo).unwrap(), Some(address));
        }
        let path = store.dir(state.repo).join(ADDRESS_FILE);
        fs::write(path, "wrong").unwrap();
        let error = store.address(state.repo).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    fn peer(byte: u8) -> OnionAddress {
        OnionAddress::from_public_key([byte; 32])
    }

    /// Adds the repo in `from` to a new store, as if it was cloned from `peers`.
    fn cloned(from: &Store, state: &State, peers: &[OnionAddress]) -> (TempDir, Store) {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let records = from.records(state.repo).unwrap().unwrap();
        let mut packs = [(Manifest::of(&PACK[..]).unwrap(), file(&PACK))];
        store.add(state.repo, &records, &mut packs, peers).unwrap();
        (data_dir, store)
    }

    #[test]
    fn remembers_who_a_repo_came_from_until_it_is_published_here() {
        let (_data_dir, own, state) = store_with_repo();
        let id = state.repo;
        let (_other_dir, store) = cloned(&own, &state, &[peer(1), peer(2)]);
        assert_eq!(store.state(id).unwrap(), Some(state));
        assert_eq!(store.peers(id).unwrap(), [peer(1), peer(2)]);
        for _ in 0..2 {
            store.replace_peers(id, &[peer(3)]).unwrap();
            assert_eq!(store.peers(id).unwrap(), [peer(3)]);
        }

        // A fetch doesn't turn a repo that is published here into another one's.
        store.set_published(id).unwrap();
        for store in [&own, &store] {
            assert_eq!(store.peers(id).unwrap(), []);
            store.replace_peers(id, &[peer(1)]).unwrap();
            assert_eq!(store.peers(id).unwrap(), []);
        }
        // What was stored before this file existed was always published here.
        fs::remove_file(own.dir(id).join(PEERS_FILE)).unwrap();
        assert_eq!(own.peers(id).unwrap(), []);
        own.set_published(id).unwrap();
    }

    #[test]
    fn says_how_to_replace_a_damaged_repo() {
        let (_data_dir, own, state) = store_with_repo();
        let id = state.repo;
        let (_other_dir, store) = cloned(&own, &state, &[peer(1)]);
        for (store, advice) in [(&own, "a new repo ID"), (&store, "clone the repo again")] {
            fs::write(store.dir(id).join(STATE_FILE), "wrong").unwrap();
            let error = store.state(id).unwrap_err().to_string();
            assert!(error.contains(advice), "{error}");
        }
        fs::write(store.dir(id).join(PEERS_FILE), "wrong").unwrap();
        let error = store.peers(id).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn lists_its_repos() {
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(Store::new(empty.path()).repos().unwrap(), []);

        let (_data_dir, store, first) = store_with_repo();
        let second = add_repo(&store);
        fs::create_dir(store.repos.join(".tmpAbC123")).unwrap();
        let repos = store.repos().unwrap();
        assert_eq!(repos.len(), 2);
        assert!(repos.contains(&first.repo) && repos.contains(&second.repo));
    }

    #[test]
    fn removes_only_the_given_repo() {
        let (_data_dir, store, removed) = store_with_repo();
        let kept = add_repo(&store);
        store.remove(removed.repo).unwrap();
        assert_eq!(store.state(removed.repo).unwrap(), None);
        assert_eq!(store.state(kept.repo).unwrap(), Some(kept));
    }

    #[test]
    fn only_the_owner_can_open_the_folders() {
        let (_data_dir, store, state) = store_with_repo();
        let dir = store.dir(state.repo);
        for dir in [&store.repos, &dir, &dir.join(PACKS_DIR)] {
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn reports_a_damaged_repo() {
        for name in [GENESIS_FILE, MEMBERSHIP_FILE, STATE_FILE] {
            let (_data_dir, store, state) = store_with_repo();
            let path = store.dir(state.repo).join(name);
            let mut contents = fs::read(&path).unwrap();
            contents[0] ^= 1;
            fs::write(&path, contents).unwrap();
            let error = store.state(state.repo).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{name}");

            fs::remove_file(&path).unwrap();
            assert!(store.state(state.repo).is_err(), "{name}");
        }

        let (_data_dir, store, state) = store_with_repo();
        let pack = state.packs[0];
        let path = manifest_path(&store.dir(state.repo).join(PACKS_DIR), pack);
        fs::write(path, "wrong").unwrap();
        let error = store.manifest(state.repo, pack).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
}
