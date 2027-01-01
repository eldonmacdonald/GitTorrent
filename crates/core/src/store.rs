//! The repos that this node has, each in a folder named after its ID.

use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tempfile::NamedTempFile;

use crate::chunks::{CHUNK_SIZE, Manifest, PackId, read_chunk};
use crate::files::{create_private_dir, describe, write_private};
use crate::onion::OnionAddress;
use crate::records::{Patch, PatchId, Records, RepoId, State};

const GENESIS_FILE: &str = "genesis";
const MEMBERSHIP_FILE: &str = "membership";
const STATE_FILE: &str = "state";
/// Has the address where this node serves the repo, once it has one.
const ADDRESS_FILE: &str = "address";
/// Lists those that this node got the repo from. It is empty or missing if this
/// node publishes the repo.
const PEERS_FILE: &str = "peers";
/// Lists others who may share the repo. Each line says whether that one ever answered
/// this node, or whether it only heard of them. It is missing if there was nobody yet.
const KNOWN_PEERS_FILE: &str = "known-peers";
/// Has the last state that git got from this node, while the stored one is newer.
/// It is missing if git got that one too.
const FETCHED_FILE: &str = "fetched";
/// Has the newest state that this node saw on a peer. It is only useful while the stored
/// one is older, such as when the peer went offline before this node had the packs.
const SEEN_FILE: &str = "seen";
/// Has the last state that this node offered to others, while it holds back a newer one that
/// its user pushed. It is missing if it offers the stored one.
const OFFERED_FILE: &str = "offered";
/// The folder of a repo that is being removed is renamed to this and its ID.
const REMOVED_PREFIX: &str = "removed-";
/// Has two files for each pack, named after its ID.
const PACKS_DIR: &str = "packs";
/// Has a file with the signed record of each patch, named after the patch's ID. Their packs
/// are here too, apart from the official ones. It is missing if there was no patch yet.
const PATCHES_DIR: &str = "patches";
/// Has a folder for each patch that was submitted here and that nobody else has yet, named
/// after the patch's ID. They are apart from the others, so that this node can't offer them
/// by mistake. It is missing if there was none yet.
const UNSENT_DIR: &str = "unsent";
/// These are in such a folder, next to the files of the pack: the signed record, and when to
/// send the patch. That is a rough record of when it was submitted, but is deleted once it
/// was sent.
const RECORD_FILE: &str = "patch";
const DUE_FILE: &str = "due";

/// Where a new state comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Git got it from others.
    Fetch,
    /// This node got it from others, and git doesn't have it yet.
    Sync,
    /// The user made it, so nobody else has it.
    Push,
}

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
        self.replace_state(id, old, state, packs, Origin::Fetch)
    }

    /// Does the same as `update`, for a state that git hasn't got yet.
    pub fn update_before_git(
        &self,
        id: RepoId,
        old: &Records,
        state: Vec<u8>,
        packs: &mut [(Manifest, File)],
    ) -> io::Result<bool> {
        self.replace_state(id, old, state, packs, Origin::Sync)
    }

    /// Does the same as `update`, for a state that the user has just made. Others could tell
    /// who made it if this node were the first to offer it. So until `release`, `held_back`
    /// returns what to offer instead.
    pub fn publish(
        &self,
        id: RepoId,
        old: &Records,
        state: Vec<u8>,
        packs: &mut [(Manifest, File)],
    ) -> io::Result<bool> {
        self.replace_state(id, old, state, packs, Origin::Push)
    }

    fn replace_state(
        &self,
        id: RepoId,
        old: &Records,
        state: Vec<u8>,
        packs: &mut [(Manifest, File)],
        origin: Origin,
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
            // If a crash follows, both are the same state, so nothing is new.
            let fetched = dir.join(FETCHED_FILE);
            if origin == Origin::Sync && !fetched.try_exists()? {
                write_private(&fetched, &old.state)?;
            }
            let offered = dir.join(OFFERED_FILE);
            if origin == Origin::Push && !offered.try_exists()? {
                write_private(&offered, &old.state)?;
            }
            write_private(&dir.join(STATE_FILE), &new.state)?;
            if origin != Origin::Push {
                // Others have this one.
                remove_if_found(&offered)?;
            }
            Ok(true)
        };
        update().map_err(|e| describe(e, "can't save the changes in", &dir))
    }

    /// Returns the records that this node offers to others while it holds back a newer state,
    /// or `None` if it offers what is stored.
    pub fn held_back(&self, id: RepoId) -> io::Result<Option<(Records, State)>> {
        let path = self.dir(id).join(OFFERED_FILE);
        let Some(state) = if_found(fs::read(&path), &path)? else {
            return Ok(None);
        };
        let Some((records, stored)) = self.load(id)? else {
            return Ok(None);
        };
        let offered = Records { state, ..records };
        // If this is damaged, there is still the stored one.
        let state = offered.verify(id).ok();
        let state = state.filter(|state| state.number < stored.number);
        Ok(state.map(|state| (offered, state)))
    }

    /// Lets this node offer the state of these records to others. If another one was pushed
    /// since, it is still held back.
    pub fn release(&self, id: RepoId, records: &Records) -> io::Result<()> {
        let path = self.dir(id).join(OFFERED_FILE);
        let describe = |e| describe(e, "can't write", &path);
        let number = records.verify(id).map_err(io::Error::other)?.number;
        let _lock = self.lock(id).map_err(describe)?;
        let Some((_, offered)) = self.held_back(id)? else {
            return remove_if_found(&path).map_err(describe);
        };
        if self.state(id)?.is_some_and(|stored| stored.number > number) {
            if offered.number < number {
                write_private(&path, &records.state).map_err(describe)?;
            }
            return Ok(());
        }
        remove_if_found(&path).map_err(describe)
    }

    /// Remembers that git got everything in the state of these records.
    pub fn set_fetched(&self, id: RepoId, records: &Records) -> io::Result<()> {
        let path = self.dir(id).join(FETCHED_FILE);
        let describe = |e| describe(e, "can't write", &path);
        let state = records.verify(id).map_err(io::Error::other)?;
        // A sync could otherwise store a newer state at the same time.
        let _lock = self.lock(id).map_err(describe)?;
        let Some(last) = self.fetched(id)? else {
            return Ok(());
        };
        if self.state(id)?.is_some_and(|new| new.number > state.number) {
            if last.number < state.number {
                write_private(&path, &records.state).map_err(describe)?;
            }
            return Ok(());
        }
        fs::remove_file(&path).map_err(describe)
    }

    /// Returns the last state that git got from this node, or `None` if that is the
    /// stored one.
    pub fn fetched(&self, id: RepoId) -> io::Result<Option<State>> {
        let path = self.dir(id).join(FETCHED_FILE);
        let Some(state) = if_found(fs::read(&path), &path)? else {
            return Ok(None);
        };
        let Some(records) = self.records(id)? else {
            return Ok(None);
        };
        let fetched = Records { state, ..records };
        fetched.verify(id).map(Some).map_err(|_| self.damaged(id))
    }

    /// Remembers the state of these records, which a peer has, unless this node saw a
    /// newer one before. Returns the newest one that it ever saw, or `None` if it doesn't
    /// have the repo. Without this, a peer with an old state could hide what is newer.
    pub fn see(&self, id: RepoId, records: &Records) -> io::Result<Option<State>> {
        if self.records(id)?.is_none() {
            return Ok(None);
        }
        let path = self.dir(id).join(SEEN_FILE);
        let describe = |e| describe(e, "can't write", &path);
        let state = records.verify(id).map_err(io::Error::other)?;
        let _lock = self.lock(id).map_err(describe)?;
        let newest = self.newest_seen(id)?;
        if newest.as_ref().is_some_and(|n| n.number >= state.number) {
            return Ok(newest);
        }
        write_private(&path, &records.state).map_err(describe)?;
        Ok(Some(state))
    }

    /// Returns the newest state that this node ever saw, whether or not it has the packs.
    pub fn newest_seen(&self, id: RepoId) -> io::Result<Option<State>> {
        let Some((records, stored)) = self.load(id)? else {
            return Ok(None);
        };
        let path = self.dir(id).join(SEEN_FILE);
        let seen = if_found(fs::read(&path), &path)?;
        // If this is damaged, there is still the stored one.
        let seen = seen.and_then(|state| Records { state, ..records }.verify(id).ok());
        Ok(Some(match seen {
            Some(seen) if seen.number > stored.number => seen,
            _ => stored,
        }))
    }

    /// Keeps others from changing a repo until the returned folder is closed.
    fn lock(&self, id: RepoId) -> io::Result<File> {
        let folder = File::open(self.dir(id))?;
        folder.lock()?;
        Ok(folder)
    }

    /// Deletes everything stored for a repo.
    pub fn remove(&self, id: RepoId) -> io::Result<()> {
        self.start_removal(id)?;
        self.finish_removal(id)
    }

    /// Makes this node not have a repo any more, all at once. What was stored is still on
    /// the disk until `finish_removal`, even if a crash comes first.
    pub fn start_removal(&self, id: RepoId) -> io::Result<()> {
        let dir = self.dir(id);
        let rename = || {
            // Whatever is changing the repo ends first. What comes later finds nothing.
            let _lock = self.lock(id)?;
            self.finish_removal(id)?;
            fs::rename(&dir, self.removed_dir(id))?;
            File::open(&self.repos)?.sync_all()
        };
        rename().map_err(|e| describe(e, "can't delete", &dir))
    }

    /// Lists the repos whose removal was started but not finished.
    pub fn unfinished_removals(&self) -> io::Result<Vec<RepoId>> {
        let is_removed = |name: &str| RepoId::parse(name.strip_prefix(REMOVED_PREFIX)?);
        list(&self.repos, is_removed)
    }

    /// Deletes what `start_removal` left, if there is anything.
    pub fn finish_removal(&self, id: RepoId) -> io::Result<()> {
        let removed = self.removed_dir(id);
        match fs::remove_dir_all(&removed) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(describe(e, "can't delete", &removed)),
            _ => Ok(()),
        }
    }

    fn removed_dir(&self, id: RepoId) -> PathBuf {
        self.repos.join(format!("{REMOVED_PREFIX}{id}"))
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

    /// Lists others who share a repo, as far as this node remembers. Unlike `peers`,
    /// this says nothing about where the repo came from.
    pub fn known_peers(&self, id: RepoId) -> io::Result<Vec<KnownPeer>> {
        let path = self.dir(id).join(KNOWN_PEERS_FILE);
        let peers = if_found(fs::read(&path), &path)?.unwrap_or_default();
        let peers = std::str::from_utf8(&peers).ok();
        peers
            .and_then(|peers| peers.lines().map(KnownPeer::parse).collect())
            .ok_or_else(|| self.damaged(id))
    }

    /// Changes nothing if this node doesn't have the repo.
    pub fn set_known_peers(&self, id: RepoId, peers: &[KnownPeer]) -> io::Result<()> {
        let path = self.dir(id).join(KNOWN_PEERS_FILE);
        let lines: String = peers.iter().map(KnownPeer::line).collect();
        match write_private(&path, lines.as_bytes()) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            result => result.map_err(|e| describe(e, "can't write", &path)),
        }
    }

    /// Lists the repos that this node has.
    pub fn repos(&self) -> io::Result<Vec<RepoId>> {
        // Anything else is being removed, or is a temporary folder that a crash left
        // behind.
        list(&self.repos, RepoId::parse)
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
        self.manifest_in(PACKS_DIR, repo, pack)
    }

    fn manifest_in(&self, dir: &str, repo: RepoId, pack: PackId) -> io::Result<Option<Manifest>> {
        let path = manifest_path(&self.dir(repo).join(dir), pack);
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
        self.chunk_in(PACKS_DIR, repo, pack, index)
    }

    fn chunk_in(
        &self,
        dir: &str,
        repo: RepoId,
        pack: PackId,
        index: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        let path = pack_path(&self.dir(repo).join(dir), pack);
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

    /// Opens one of a repo's packs. What is in it isn't checked.
    pub fn pack(&self, repo: RepoId, pack: PackId) -> io::Result<File> {
        let path = self.pack_path(repo, pack);
        File::open(&path).map_err(|e| describe(e, "can't read", &path))
    }

    /// Where one of a repo's packs is, if this node has it.
    pub fn pack_path(&self, repo: RepoId, pack: PackId) -> PathBuf {
        pack_path(&self.dir(repo).join(PACKS_DIR), pack)
    }

    /// Replaces a git repo's pack at `path` with a hard link to the same pack here,
    /// so that it takes up space only once. Deleting either one leaves the other.
    /// Returns false if this node doesn't have a pack with exactly the same bytes.
    pub fn share_pack(&self, repo: RepoId, path: &Path) -> io::Result<bool> {
        let git_pack = File::open(path)?;
        let id = Manifest::of(&git_pack)?.id();
        let stored = self.pack_path(repo, id);
        let Some(stored_pack) = if_found(File::open(&stored), &stored)? else {
            return Ok(false);
        };
        let (ours, gits) = (stored_pack.metadata()?, git_pack.metadata()?);
        if (ours.dev(), ours.ino()) == (gits.dev(), gits.ino()) {
            return Ok(true);
        }
        if ours.dev() != gits.dev() {
            return Ok(false);
        }
        // A damaged one must not replace a good one.
        if Manifest::of(&stored_pack)?.id() != id {
            return Ok(false);
        }
        // Nobody else can open the folder here, but the git repo's can be shared.
        stored_pack.set_permissions(gits.permissions())?;
        let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
        // A crash can leave this name behind. Git deletes such files when it cleans
        // up.
        let link = tempfile::Builder::new()
            .prefix("tmp_pack_")
            .make_in(folder, |link| fs::hard_link(&stored, link))?;
        link.into_temp_path().persist(path)?;
        Ok(true)
    }

    /// Saves a patch with its pack, which must have been checked. `signed` is what
    /// `Patch::sign` returned. From now on, this node offers it to others. If it was submitted
    /// here, it isn't unsent any more.
    pub fn add_patch(
        &self,
        repo: RepoId,
        signed: &[u8],
        (manifest, pack): &mut (Manifest, File),
    ) -> io::Result<PatchId> {
        let patch = Patch::verify(signed, repo).filter(|patch| patch.pack == manifest.id());
        let patch = patch.ok_or_else(|| io::Error::other("this isn't a valid patch"))?;
        let dir = self.dir(repo).join(PATCHES_DIR);
        let mut add = || {
            // Otherwise the repo could be removed at the same time.
            let _lock = self.lock(repo)?;
            create_private_dir(&dir)?;
            // Until the record is there, nobody asks for the pack.
            save_pack(&dir, manifest, pack)?;
            write_private(&dir.join(patch.id().to_string()), signed)?;
            // If a crash comes first, `set_sent` does this later.
            match fs::remove_dir_all(self.unsent_dir(repo, patch.id())) {
                Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        };
        add().map_err(|e| describe(e, "can't save the patch in", &dir))?;
        Ok(patch.id())
    }

    fn unsent_dir(&self, repo: RepoId, patch: PatchId) -> PathBuf {
        self.dir(repo).join(unsent(patch))
    }

    /// Saves a patch that was submitted here, to be sent at the time `due`. Until `set_sent`,
    /// only the functions with `unsent` in their names find it.
    pub fn add_unsent_patch(
        &self,
        repo: RepoId,
        signed: &[u8],
        (manifest, pack): &mut (Manifest, File),
        due: SystemTime,
    ) -> io::Result<PatchId> {
        let patch = Patch::verify(signed, repo).filter(|patch| patch.pack == manifest.id());
        let patch = patch.ok_or_else(|| io::Error::other("this isn't a valid patch"))?;
        let folder = self.dir(repo).join(UNSENT_DIR);
        let mut add = || {
            // Otherwise the repo could be removed at the same time.
            let _lock = self.lock(repo)?;
            create_private_dir(&folder)?;
            let temp = tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(&folder)?;
            save_pack(temp.path(), manifest, pack)?;
            write_private(&temp.path().join(DUE_FILE), &encode_time(due))?;
            write_private(&temp.path().join(RECORD_FILE), signed)?;
            fs::rename(temp.path(), self.unsent_dir(repo, patch.id()))?;
            File::open(&folder)?.sync_all()
        };
        add().map_err(|e| describe(e, "can't save the patch in", &folder))?;
        Ok(patch.id())
    }

    /// Lists the patches that were submitted here and not sent yet, and when each is due.
    pub fn unsent_patches(&self, repo: RepoId) -> io::Result<Vec<(PatchId, SystemTime)>> {
        let mut patches = list(&self.dir(repo).join(UNSENT_DIR), PatchId::parse)?;
        patches.sort_unstable();
        let due = |id| {
            let path = self.unsent_dir(repo, id).join(DUE_FILE);
            // If this is damaged, it was due long ago.
            let time = if_found(fs::read(&path), &path)?;
            let time = time.and_then(|time| decode_time(&time));
            Ok((id, time.unwrap_or(SystemTime::UNIX_EPOCH)))
        };
        patches.into_iter().map(due).collect()
    }

    /// Changes when an unsent patch is due.
    pub fn set_due(&self, repo: RepoId, patch: PatchId, due: SystemTime) -> io::Result<()> {
        let path = self.unsent_dir(repo, patch).join(DUE_FILE);
        write_private(&path, &encode_time(due)).map_err(|e| describe(e, "can't write", &path))
    }

    /// Makes an unsent patch one that this node offers to others, because one of them has it.
    pub fn set_sent(&self, repo: RepoId, patch: PatchId) -> io::Result<()> {
        let Some(signed) = self.unsent_patch(repo, patch)? else {
            return Ok(());
        };
        let valid = Patch::verify(&signed, repo).ok_or_else(|| self.damaged_patch(repo, patch))?;
        let pack = pack_path(&self.unsent_dir(repo, patch), valid.pack);
        let pack = File::open(&pack).map_err(|e| describe(e, "can't read", &pack))?;
        let manifest = Manifest::of(&pack)?;
        self.add_patch(repo, &signed, &mut (manifest, pack))?;
        Ok(())
    }

    /// Like `patch`, but for one that wasn't sent yet.
    pub fn unsent_patch(&self, repo: RepoId, patch: PatchId) -> io::Result<Option<Vec<u8>>> {
        let path = self.unsent_dir(repo, patch).join(RECORD_FILE);
        if_found(fs::read(&path), &path)
    }

    /// Like `manifest`, but for the pack of an unsent patch.
    pub fn unsent_manifest(
        &self,
        repo: RepoId,
        patch: PatchId,
        pack: PackId,
    ) -> io::Result<Option<Manifest>> {
        self.manifest_in(&unsent(patch), repo, pack)
    }

    /// Like `chunk`, but for the pack of an unsent patch.
    pub fn unsent_chunk(
        &self,
        repo: RepoId,
        patch: PatchId,
        pack: PackId,
        index: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        self.chunk_in(&unsent(patch), repo, pack, index)
    }

    /// Lists the patches that this node has for a repo, without those that weren't sent yet.
    pub fn patches(&self, repo: RepoId) -> io::Result<Vec<PatchId>> {
        // The other files are packs.
        let mut patches = list(&self.dir(repo).join(PATCHES_DIR), PatchId::parse)?;
        // The order on the disk could show something about this computer.
        patches.sort_unstable();
        Ok(patches)
    }

    /// Reads a patch's signed record, or returns `None` if this node doesn't have it. It
    /// isn't checked, because whoever gets it has to do that anyway.
    pub fn patch(&self, repo: RepoId, patch: PatchId) -> io::Result<Option<Vec<u8>>> {
        let path = self.dir(repo).join(PATCHES_DIR).join(patch.to_string());
        if_found(fs::read(&path), &path)
    }

    /// Like `patch`, but checks the record and reads what is in it. This also finds a patch
    /// that wasn't sent yet.
    pub fn read_patch(&self, repo: RepoId, id: PatchId) -> io::Result<Option<Patch>> {
        let signed = match self.patch(repo, id)? {
            None => self.unsent_patch(repo, id)?,
            signed => signed,
        };
        let Some(signed) = signed else {
            return Ok(None);
        };
        let patch = Patch::verify(&signed, repo).filter(|patch| patch.id() == id);
        patch.map(Some).ok_or_else(|| self.damaged_patch(repo, id))
    }

    fn damaged_patch(&self, repo: RepoId, id: PatchId) -> io::Error {
        let sent = self.dir(repo).join(PATCHES_DIR).join(id.to_string());
        let (path, advice) = if sent.exists() {
            let advice = "To get it again from others, delete it, then run: git fetch";
            (sent, advice)
        } else {
            let advice = "Delete that folder, then submit the patch again";
            (self.unsent_dir(repo, id), advice)
        };
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{} is damaged. {advice}", path.display()),
        )
    }

    /// Like `manifest`, but for the pack of a patch.
    pub fn patch_manifest(&self, repo: RepoId, pack: PackId) -> io::Result<Option<Manifest>> {
        self.manifest_in(PATCHES_DIR, repo, pack)
    }

    /// Like `chunk`, but for the pack of a patch.
    pub fn patch_chunk(
        &self,
        repo: RepoId,
        pack: PackId,
        index: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        self.chunk_in(PATCHES_DIR, repo, pack, index)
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

/// The folder of an unsent patch, in that of its repo.
fn unsent(patch: PatchId) -> String {
    format!("{UNSENT_DIR}/{patch}")
}

/// In milliseconds since the start of 1970.
fn encode_time(time: SystemTime) -> Vec<u8> {
    let since = time.duration_since(SystemTime::UNIX_EPOCH);
    let milliseconds = since.unwrap_or_default().as_millis();
    format!("{milliseconds}\n").into_bytes()
}

fn decode_time(time: &[u8]) -> Option<SystemTime> {
    let milliseconds = std::str::from_utf8(time).ok()?.trim_end().parse().ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(milliseconds))
}

/// Lists what is in the folder `dir` and has a name from which `parse` gets an ID.
fn list<T>(dir: &Path, parse: impl Fn(&str) -> Option<T>) -> io::Result<Vec<T>> {
    let describe = |e| describe(e, "can't read", dir);
    let Some(entries) = if_found(fs::read_dir(dir), dir)? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry.map_err(describe)?.file_name();
        ids.extend(name.to_str().and_then(&parse));
    }
    Ok(ids)
}

/// Writes one address on each line.
fn encode_peers(peers: &[OnionAddress]) -> Vec<u8> {
    let lines = peers.iter().map(|peer| format!("{peer}\n"));
    lines.collect::<String>().into_bytes()
}

/// Someone else who may share a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownPeer {
    pub address: OnionAddress,
    /// Whether it ever answered this node. If not, others only claim that it is there.
    pub has_answered: bool,
}

impl KnownPeer {
    fn line(&self) -> String {
        let how = if self.has_answered {
            "answered"
        } else {
            "heard-of"
        };
        format!("{how} {}\n", self.address)
    }

    fn parse(line: &str) -> Option<Self> {
        let (how, address) = line.split_once(' ')?;
        let has_answered = match how {
            "answered" => true,
            "heard-of" => false,
            _ => return None,
        };
        let address = OnionAddress::parse(address)?;
        Some(Self {
            address,
            has_answered,
        })
    }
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

fn remove_if_found(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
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
        add_repo_of_with(store, alice, &PACK)
    }

    fn add_repo_with(store: &Store, pack: &[u8]) -> State {
        add_repo_of_with(store, &identity(), pack)
    }

    fn add_repo_of_with(store: &Store, alice: &Identity, pack: &[u8]) -> State {
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let manifest = Manifest::of(pack).unwrap();
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: vec![manifest.id()],
        };
        let records = Records::new(&genesis, &state, alice);
        let mut packs = [(manifest, file(pack))];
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

    /// A signed patch of someone who isn't a maintainer, and its pack.
    fn patch(repo: RepoId, contents: &[u8]) -> (Vec<u8>, (Manifest, File)) {
        let bob = identity();
        let manifest = Manifest::of(contents).unwrap();
        let patch = Patch {
            repo,
            author: bob.public_key(),
            random: [1; 32],
            revision: 1,
            nickname: "bob".to_owned(),
            title: "Title".to_owned(),
            day: 1,
            base: vec!["a".repeat(40)],
            head: "b".repeat(40),
            pack: manifest.id(),
        };
        (patch.sign(&bob), (manifest, file(contents)))
    }

    #[test]
    fn patches_are_kept_apart_from_what_is_official() {
        let (_data_dir, store, state) = store_with_repo();
        let repo = state.repo;
        assert_eq!(store.patches(repo).unwrap(), []);
        let mut ids = Vec::new();
        for contents in [&PACK[..], b"two", b"three"] {
            let (signed, mut pack) = patch(repo, contents);
            let id = store.add_patch(repo, &signed, &mut pack).unwrap();
            assert_eq!(store.patch(repo, id).unwrap(), Some(signed));
            let pack = pack.0.id();
            let manifest = store.patch_manifest(repo, pack).unwrap();
            assert_eq!(manifest, Some(Manifest::of(contents).unwrap()));
            let first = contents.chunks(CHUNK_SIZE).next().unwrap();
            let chunk = |index| store.patch_chunk(repo, pack, index).unwrap();
            assert_eq!(chunk(0).unwrap(), first);
            assert_eq!(chunk(2), None);
            // One of them happens to be the same as an official pack.
            let official = store.manifest(repo, pack).unwrap();
            assert_eq!(official.is_some(), pack == state.packs[0]);
            ids.push(id);
        }
        // The order doesn't tell which one came first.
        ids.sort_unstable();
        assert_eq!(store.patches(repo).unwrap(), ids);
        assert_eq!(store.state(repo).unwrap(), Some(state));
        let other = PatchId::parse(&"0".repeat(64)).unwrap();
        assert_eq!(store.patch(repo, other).unwrap(), None);

        // Only the user can read them.
        let dir = store.dir(repo).join(PATCHES_DIR);
        for entry in fs::read_dir(dir).unwrap() {
            let mode = entry.unwrap().metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        store.remove(repo).unwrap();
        assert_eq!(store.patches(repo).unwrap(), []);
    }

    #[test]
    fn a_patch_is_saved_only_with_its_own_repo_and_pack() {
        let (_data_dir, store, state) = store_with_repo();
        let other = add_repo_with(&store, b"other");
        let (signed, mut pack) = patch(state.repo, b"one");
        assert!(store.add_patch(other.repo, &signed, &mut pack).is_err());
        let mut wrong = patch(state.repo, b"two").1;
        assert!(store.add_patch(state.repo, &signed, &mut wrong).is_err());
        let mut changed = signed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(store.add_patch(state.repo, &changed, &mut pack).is_err());
        for repo in [state.repo, other.repo] {
            assert_eq!(store.patches(repo).unwrap(), []);
            assert!(!store.dir(repo).join(PATCHES_DIR).exists());
        }

        // Nor for a repo that was removed in the meantime.
        store.remove(state.repo).unwrap();
        assert!(store.add_patch(state.repo, &signed, &mut pack).is_err());
        assert!(!store.dir(state.repo).exists());
    }

    #[test]
    fn a_patch_is_read_only_if_its_record_is_genuine() {
        let (_data_dir, store, state) = store_with_repo();
        let repo = state.repo;
        let (signed, mut pack) = patch(repo, b"one");
        let id = store.add_patch(repo, &signed, &mut pack).unwrap();
        let read = store.read_patch(repo, id).unwrap().unwrap();
        assert_eq!((read.id(), read.title.as_str()), (id, "Title"));
        let other = PatchId::parse(&"0".repeat(64)).unwrap();
        assert_eq!(store.read_patch(repo, other).unwrap(), None);

        // It is also wrong under the name of another patch.
        let dir = store.dir(repo).join(PATCHES_DIR);
        fs::write(dir.join(other.to_string()), &signed).unwrap();
        fs::write(dir.join(id.to_string()), b"damaged").unwrap();
        for damaged in [other, id] {
            let error = store.read_patch(repo, damaged).unwrap_err().to_string();
            let path = dir.join(damaged.to_string());
            let expected = format!("{} is damaged. ", path.display());
            assert!(error.starts_with(&expected), "{error}");
        }
    }

    fn minutes(minutes: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(minutes * 60)
    }

    #[test]
    fn an_unsent_patch_is_apart_from_the_others_until_it_was_sent() {
        let (_data_dir, store, state) = store_with_repo();
        let repo = state.repo;
        assert_eq!(store.unsent_patches(repo).unwrap(), []);
        let (signed, mut pack) = patch(repo, b"one");
        let pack_id = pack.0.id();
        let id = store
            .add_unsent_patch(repo, &signed, &mut pack, minutes(7))
            .unwrap();
        assert_eq!(store.unsent_patches(repo).unwrap(), [(id, minutes(7))]);
        store.set_due(repo, id, minutes(9)).unwrap();
        assert_eq!(store.unsent_patches(repo).unwrap(), [(id, minutes(9))]);

        // Only whoever asks for an unsent one gets it.
        assert_eq!(store.patches(repo).unwrap(), []);
        assert_eq!(store.patch(repo, id).unwrap(), None);
        assert_eq!(store.patch_manifest(repo, pack_id).unwrap(), None);
        assert_eq!(store.patch_chunk(repo, pack_id, 0).unwrap(), None);
        assert_eq!(store.chunk(repo, pack_id, 0).unwrap(), None);
        let found = store.unsent_patch(repo, id).unwrap();
        assert_eq!(found.as_ref(), Some(&signed));
        let manifest = store.unsent_manifest(repo, id, pack_id).unwrap();
        assert_eq!(manifest.as_ref(), Some(&pack.0));
        let chunk = |index| store.unsent_chunk(repo, id, pack_id, index).unwrap();
        assert_eq!(chunk(0).unwrap(), b"one");
        assert_eq!(chunk(1), None);
        let other = PatchId::parse(&"0".repeat(64)).unwrap();
        assert_eq!(store.unsent_manifest(repo, other, pack_id).unwrap(), None);
        // The user can still list it.
        let read = store.read_patch(repo, id).unwrap().unwrap();
        assert_eq!(read.title, "Title");

        store.set_sent(repo, id).unwrap();
        assert_eq!(store.unsent_patches(repo).unwrap(), []);
        assert_eq!(store.unsent_patch(repo, id).unwrap(), None);
        assert_eq!(store.patches(repo).unwrap(), [id]);
        assert_eq!(store.patch(repo, id).unwrap(), Some(signed));
        let chunk = store.patch_chunk(repo, pack_id, 0).unwrap();
        assert_eq!(chunk.unwrap(), b"one");
        // Nothing of when it was submitted is left.
        let unsent = store.dir(repo).join(UNSENT_DIR);
        assert_eq!(fs::read_dir(unsent).unwrap().count(), 0);
        // Doing it again, or too late, changes nothing.
        store.set_sent(repo, id).unwrap();
        let error = store.set_due(repo, id, minutes(1)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(store.patches(repo).unwrap(), [id]);
    }

    #[test]
    fn an_unsent_patch_that_others_gave_back_isnt_unsent_any_more() {
        let (_data_dir, store, state) = store_with_repo();
        let repo = state.repo;
        let (signed, mut pack) = patch(repo, b"one");
        let id = store.add_unsent_patch(repo, &signed, &mut pack, minutes(7));
        let id = id.unwrap();
        let (second, mut other) = patch(repo, b"two");
        let waiting = store.add_unsent_patch(repo, &second, &mut other, minutes(8));
        let waiting = waiting.unwrap();
        store.add_patch(repo, &signed, &mut pack).unwrap();
        let unsent = store.unsent_patches(repo).unwrap();
        assert_eq!(unsent, [(waiting, minutes(8))]);
        assert_eq!(store.patches(repo).unwrap(), [id]);
    }

    #[test]
    fn an_unsent_patch_is_saved_only_with_its_own_repo_and_pack() {
        let (_data_dir, store, state) = store_with_repo();
        let repo = state.repo;
        let (signed, mut pack) = patch(repo, b"one");
        let (_, mut other) = patch(repo, b"two");
        let add = |repo, pack: &mut _| store.add_unsent_patch(repo, &signed, pack, minutes(1));
        add(repo, &mut other).unwrap_err();
        let another = add_repo(&store).repo;
        add(another, &mut pack).unwrap_err();
        assert_eq!(store.unsent_patches(repo).unwrap(), []);
        // One that is being removed gets none either.
        store.remove(repo).unwrap();
        add(repo, &mut pack).unwrap_err();
        assert!(!store.dir(repo).exists());
    }

    #[test]
    fn a_damaged_unsent_patch_is_due_or_says_what_to_do() {
        let (_data_dir, store, state) = store_with_repo();
        let repo = state.repo;
        let (signed, mut pack) = patch(repo, b"one");
        let id = store.add_unsent_patch(repo, &signed, &mut pack, minutes(7));
        let id = id.unwrap();
        let folder = store.dir(repo).join(UNSENT_DIR).join(id.to_string());
        for damaged in ["", "soon", "-1", "99999999999999999999999"] {
            fs::write(folder.join(DUE_FILE), damaged).unwrap();
            let unsent = store.unsent_patches(repo).unwrap();
            assert_eq!(unsent, [(id, SystemTime::UNIX_EPOCH)], "{damaged}");
        }
        fs::remove_file(folder.join(DUE_FILE)).unwrap();
        let unsent = store.unsent_patches(repo).unwrap();
        assert_eq!(unsent, [(id, SystemTime::UNIX_EPOCH)]);

        fs::write(folder.join(RECORD_FILE), "damaged").unwrap();
        let expected = format!(
            "{} is damaged. Delete that folder, then submit the patch again",
            folder.display()
        );
        let error = store.read_patch(repo, id).unwrap_err();
        assert_eq!(error.to_string(), expected);
        let error = store.set_sent(repo, id).unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_eq!(store.patches(repo).unwrap(), []);
    }

    /// The state after this one, with a pack that has these contents.
    fn next(state: &State, contents: &[u8]) -> (State, [(Manifest, File); 1]) {
        let manifest = Manifest::of(contents).unwrap();
        let mut state = state.clone();
        state.number += 1;
        state.packs.push(manifest.id());
        (state, [(manifest, file(contents))])
    }

    #[test]
    fn what_was_published_is_held_back_until_it_is_released() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let first = add_repo_of(&store, &alice);
        let repo = first.repo;
        let held_back = || {
            store
                .held_back(repo)
                .unwrap()
                .map(|(_, state)| state.number)
        };
        let publish = |state: &State, contents: &[u8]| {
            let old = store.records(repo).unwrap().unwrap();
            let (state, mut packs) = next(state, contents);
            assert!(
                store
                    .publish(repo, &old, state.sign(&alice), &mut packs)
                    .unwrap()
            );
            (state, store.records(repo).unwrap().unwrap())
        };
        assert_eq!(held_back(), None);
        let old = store.records(repo).unwrap().unwrap();
        let (second, second_records) = publish(&first, b"second");
        assert_eq!(store.state(repo).unwrap(), Some(second.clone()));
        let (offered, state) = store.held_back(repo).unwrap().unwrap();
        assert_eq!((offered, state), (old.clone(), first.clone()));

        // What is offered stays the same, until the first of the new ones is released.
        let (third, third_records) = publish(&second, b"third");
        assert_eq!(held_back(), Some(1));
        store.release(repo, &second_records).unwrap();
        assert_eq!(held_back(), Some(2));
        // An older one that is released late doesn't bring it back.
        store.release(repo, &old).unwrap();
        assert_eq!(held_back(), Some(2));
        store.release(repo, &third_records).unwrap();
        assert_eq!(held_back(), None);
        assert!(!store.dir(repo).join(OFFERED_FILE).exists());
        store.release(repo, &third_records).unwrap();

        // Others have whatever came from them.
        let (fourth, records) = publish(&third, b"fourth");
        assert_eq!(held_back(), Some(3));
        let (fifth, mut packs) = next(&fourth, b"fifth");
        let signed = fifth.sign(&alice);
        assert!(
            store
                .update_before_git(repo, &records, signed, &mut packs)
                .unwrap()
        );
        assert_eq!(held_back(), None);

        // If the file is damaged, the node offers what is stored.
        publish(&fifth, b"sixth");
        fs::write(store.dir(repo).join(OFFERED_FILE), "damaged").unwrap();
        assert_eq!(held_back(), None);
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
    fn remembers_what_git_got_last_while_there_is_something_newer() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let mut state = add_repo_of(&store, &alice);
        let id = state.repo;
        let records = || store.records(id).unwrap().unwrap();
        let mut next = |update: fn(&Store, RepoId, &Records, Vec<u8>) -> io::Result<bool>| {
            state.number += 1;
            let old = records();
            assert!(update(&store, id, &old, state.sign(&alice)).unwrap());
            records()
        };
        let sync: fn(&Store, RepoId, &Records, Vec<u8>) -> _ =
            |store, id, old, state| store.update_before_git(id, old, state, &mut []);
        let fetched = || store.fetched(id).unwrap().map(|state| state.number);

        let first = records();
        let second = next(|store, id, old, state| store.update(id, old, state, &mut []));
        assert_eq!(fetched(), None);
        let third = next(sync);
        assert_eq!(fetched(), Some(2));
        let fourth = next(sync);
        assert_eq!(fetched(), Some(2));

        // Git can get an older state while a sync stores a newer one.
        for (records, expected) in [
            (&first, Some(2)),
            (&second, Some(2)),
            (&third, Some(3)),
            (&second, Some(3)),
            (&fourth, None),
            (&first, None),
        ] {
            store.set_fetched(id, records).unwrap();
            assert_eq!(fetched(), expected);
        }

        next(sync);
        assert_eq!(fetched(), Some(4));
        fs::write(store.dir(id).join(FETCHED_FILE), "wrong").unwrap();
        let error = store.fetched(id).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn remembers_the_newest_state_that_it_saw() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let mut state = add_repo_of(&store, &alice);
        let id = state.repo;
        let first = store.records(id).unwrap().unwrap();
        let mut signed = |number| {
            state.number = number;
            state.sign(&alice)
        };
        let [second, third, fourth] = [2, 3, 4].map(&mut signed);
        let with = |state: &Vec<u8>| Records {
            state: state.clone(),
            ..first.clone()
        };
        // A new one each time, as after a restart.
        let store = || Store::new(data_dir.path());
        let newest = || store().newest_seen(id).unwrap().unwrap().number;
        assert_eq!(newest(), 1);
        for (seen, expected) in [
            (&first.state, 1),
            (&third, 3),
            (&second, 3),
            (&first.state, 3),
            (&third, 3),
        ] {
            let found = store().see(id, &with(seen)).unwrap().unwrap();
            assert_eq!(found.number, expected);
            assert_eq!(newest(), expected);
            // It doesn't have the packs of any but the first one.
            assert_eq!(store().state(id).unwrap().unwrap().number, 1);
        }

        // Nobody else can make this up.
        let mut forged = store().state(id).unwrap().unwrap();
        forged.number = 9;
        assert!(store().see(id, &with(&forged.sign(&identity()))).is_err());
        assert_eq!(newest(), 3);

        // Once it has a newer one, only that matters.
        assert!(store().update(id, &first, fourth, &mut []).unwrap());
        assert_eq!(newest(), 4);
        let found = store().see(id, &with(&third)).unwrap().unwrap();
        assert_eq!(found.number, 4);
        fs::write(store().dir(id).join(SEEN_FILE), "wrong").unwrap();
        assert_eq!(newest(), 4);

        // This doesn't bring back a repo that was removed.
        store().remove(id).unwrap();
        assert_eq!(store().see(id, &with(&third)).unwrap(), None);
        assert_eq!(store().newest_seen(id).unwrap(), None);
        assert_eq!(store().repos().unwrap(), []);
    }

    #[test]
    fn a_git_repo_can_share_a_pack_and_each_can_be_deleted() {
        let (data_dir, store, state) = store_with_repo();
        let (repo, folder) = (state.repo, data_dir.path().join("git"));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("pack-1.pack");
        let stored = pack_path(&store.dir(repo).join(PACKS_DIR), state.packs[0]);
        let inode = |path: &Path| fs::metadata(path).unwrap().ino();
        // The second one is another clone, and the third one is already shared.
        let other = folder.join("pack-2.pack");
        for path in [&path, &other, &path] {
            if !path.exists() {
                fs::write(path, PACK).unwrap();
                fs::set_permissions(path, Permissions::from_mode(0o444)).unwrap();
            }
            assert!(store.share_pack(repo, path).unwrap());
            assert_eq!(inode(path), inode(&stored));
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o444);
        }
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);

        fs::remove_file(&path).unwrap();
        assert!(store.chunk(repo, state.packs[0], 1).unwrap().is_some());
        store.remove(repo).unwrap();
        assert!(fs::read(&other).unwrap() == PACK);
    }

    #[test]
    fn only_a_pack_with_the_same_good_bytes_is_shared() {
        let (data_dir, store, state) = store_with_repo();
        let path = data_dir.path().join("pack-1.pack");
        let refuses = |repo, contents: &[u8]| {
            fs::write(&path, contents).unwrap();
            let before = fs::metadata(&path).unwrap().ino();
            assert!(!store.share_pack(repo, &path).unwrap());
            assert_eq!(fs::metadata(&path).unwrap().ino(), before);
            assert!(fs::read(&path).unwrap() == contents);
        };
        refuses(state.repo, b"other");
        refuses(add_repo_with(&store, b"another").repo, &PACK);
        let stored = pack_path(&store.dir(state.repo).join(PACKS_DIR), state.packs[0]);
        let mut damaged = PACK;
        damaged[0] ^= 1;
        fs::write(stored, damaged).unwrap();
        refuses(state.repo, &PACK);
        assert!(store.share_pack(state.repo, &path.join("missing")).is_err());
    }

    /// Needs a second file system.
    #[test]
    fn a_git_repo_on_another_drive_keeps_its_own_pack() {
        let (data_dir, store, state) = store_with_repo();
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let device = |dir: &TempDir| fs::metadata(dir.path()).unwrap().dev();
        if device(&other) == device(&data_dir) {
            return;
        }
        let path = other.path().join("pack-1.pack");
        fs::write(&path, PACK).unwrap();
        assert!(!store.share_pack(state.repo, &path).unwrap());
        assert!(fs::read(&path).unwrap() == PACK);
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
            let error = store.pack(repo, pack).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::NotFound);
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
    fn remembers_who_else_shares_a_repo() {
        let (_data_dir, store, state) = store_with_repo();
        let id = state.repo;
        assert_eq!(store.known_peers(id).unwrap(), []);
        let known = |number, has_answered| KnownPeer {
            address: peer(number),
            has_answered,
        };
        let (first, second) = (known(1, true), known(2, false));
        for known in [&[first, second][..], &[second], &[]] {
            store.set_known_peers(id, known).unwrap();
            assert_eq!(store.known_peers(id).unwrap(), known);
            // The repo still doesn't come from any of them.
            assert_eq!(store.peers(id).unwrap(), []);
        }
        let path = store.dir(id).join(KNOWN_PEERS_FILE);
        for bad in ["answered 192.0.2.1\n".to_owned(), format!("{}\n", peer(1))] {
            fs::write(&path, bad).unwrap();
            let error = store.known_peers(id).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }

        // This doesn't bring back a repo that was removed.
        store.remove(id).unwrap();
        store.set_known_peers(id, &[first]).unwrap();
        assert_eq!(store.known_peers(id).unwrap(), []);
        assert_eq!(store.repos().unwrap(), []);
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
    fn a_removal_happens_at_once_and_can_be_finished_after_a_crash() {
        let (data_dir, store, state) = store_with_repo();
        let (repo, kept) = (state.repo, add_repo(&store).repo);
        let records = store.records(repo).unwrap().unwrap();
        assert_eq!(store.unfinished_removals().unwrap(), []);
        // This happens again if the user got the repo in between.
        for _ in 0..2 {
            store.start_removal(repo).unwrap();
            let store = Store::new(data_dir.path());
            assert_eq!(store.repos().unwrap(), [kept]);
            assert_eq!(store.records(repo).unwrap(), None);
            assert_eq!(store.unfinished_removals().unwrap(), [repo]);
            let mut packs = [(Manifest::of(&PACK[..]).unwrap(), file(&PACK))];
            store.add(repo, &records, &mut packs, &[]).unwrap();
            assert_eq!(store.records(repo).unwrap(), Some(records.clone()));
        }
        // What the user got since stays.
        store.finish_removal(repo).unwrap();
        assert_eq!(store.unfinished_removals().unwrap(), []);
        assert_eq!(store.repos().unwrap().len(), 2);
        store.finish_removal(repo).unwrap();

        store.remove(repo).unwrap();
        assert!(store.start_removal(repo).is_err());
        assert_eq!(fs::read_dir(&store.repos).unwrap().count(), 1);
    }

    #[test]
    fn a_change_that_waited_for_a_removal_doesnt_bring_the_repo_back() {
        let data_dir = tempfile::tempdir().unwrap();
        let store = Store::new(data_dir.path());
        let alice = identity();
        let mut state = add_repo_of(&store, &alice);
        let old = store.records(state.repo).unwrap().unwrap();
        state.number += 1;
        let lock = store.lock(state.repo).unwrap();
        std::thread::scope(|scope| {
            let update = scope.spawn(|| {
                let mut packs = [(Manifest::of(&b"new"[..]).unwrap(), file(b"new"))];
                store.update(state.repo, &old, state.sign(&alice), &mut packs)
            });
            // By then, it waits for the lock.
            std::thread::sleep(std::time::Duration::from_millis(100));
            fs::rename(store.dir(state.repo), store.removed_dir(state.repo)).unwrap();
            drop(lock);
            assert!(!update.join().unwrap().unwrap());
        });
        assert_eq!(store.repos().unwrap(), []);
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
