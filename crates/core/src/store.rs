//! The repos that this node has, each in a folder named after its ID.

use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::chunks::{CHUNK_SIZE, Manifest, PackId, read_chunk};
use crate::files::{create_private_dir, describe};
use crate::records::{Genesis, Records, RepoId, State};

const GENESIS_FILE: &str = "genesis";
const STATE_FILE: &str = "state";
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

    /// Saves a new repo, given its first state as `State::sign` returns it, and
    /// the pack that this state lists.
    pub fn add(
        &self,
        genesis: &Genesis,
        signed_state: &[u8],
        manifest: &Manifest,
        pack: &mut File,
    ) -> io::Result<()> {
        let dir = self.dir(genesis.id());
        self.write_new(&dir, genesis, signed_state, manifest, pack)
            .map_err(|e| describe(e, "can't save the repo in", &dir))
    }

    fn write_new(
        &self,
        dir: &Path,
        genesis: &Genesis,
        signed_state: &[u8],
        manifest: &Manifest,
        pack: &mut File,
    ) -> io::Result<()> {
        create_private_dir(&self.repos)?;
        // Moving the folder into place once it is complete means a crash can't
        // leave half a repo behind.
        let temp = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&self.repos)?;
        let packs = temp.path().join(PACKS_DIR);
        create_private_dir(&packs)?;
        pack.rewind()?;
        let mut copy = File::create_new(pack_path(&packs, manifest.id()))?;
        io::copy(pack, &mut copy)?;
        copy.sync_all()?;
        for (path, contents) in [
            (manifest_path(&packs, manifest.id()), &manifest.encode()[..]),
            (temp.path().join(GENESIS_FILE), &genesis.encode()),
            (temp.path().join(STATE_FILE), signed_state),
        ] {
            let mut file = File::create_new(path)?;
            file.write_all(contents)?;
            file.sync_all()?;
        }
        File::open(packs)?.sync_all()?;
        File::open(temp.path())?.sync_all()?;
        fs::rename(temp.path(), dir)?;
        File::open(&self.repos)?.sync_all()
    }

    /// Deletes everything stored for a repo.
    pub fn remove(&self, id: RepoId) -> io::Result<()> {
        let dir = self.dir(id);
        fs::remove_dir_all(&dir).map_err(|e| describe(e, "can't delete", &dir))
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
        io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{} is damaged. To start over with a new repo ID, move that folder elsewhere first",
                self.dir(id).display()
            ),
        )
    }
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

    /// Has two chunks, the second of which is short.
    static PACK: [u8; CHUNK_SIZE + 3] = [7; CHUNK_SIZE + 3];

    /// A store with one repo in it.
    fn store_with_repo() -> (TempDir, Store, State) {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let state = add_repo(&store);
        (data_dir, store, state)
    }

    fn add_repo(store: &Store) -> State {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(&alice).unwrap();
        let mut pack = tempfile::tempfile().unwrap();
        pack.write_all(&PACK).unwrap();
        let manifest = Manifest::of(&PACK[..]).unwrap();
        let state = State {
            repo: genesis.id(),
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: vec![manifest.id()],
        };
        let signed = state.sign(&alice);
        store.add(&genesis, &signed, &manifest, &mut pack).unwrap();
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
    fn has_no_pack_that_the_repo_doesnt_have() {
        let (_data_dir, store, state) = store_with_repo();
        let unknown_pack = Manifest::of(&b"other"[..]).unwrap().id();
        let unknown_repo =
            Genesis::generate(&Identity::generate(Nickname::parse("bob").unwrap()).unwrap());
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
        for name in [GENESIS_FILE, STATE_FILE] {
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
