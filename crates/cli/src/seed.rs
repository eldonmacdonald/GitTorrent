//! Keeps what this node got of a repo and serves it to others, so that the repo
//! stays available while those that it came from are offline.

use std::error::Error;
use std::fs::File;
use std::io::{self, IsTerminal, Seek, Write};
use std::path::{Path, PathBuf};

use gittorrent_core::chunks::{Manifest, PackId};
use gittorrent_core::files::describe;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Records, RepoId, State};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::pack::keep_pack;
use gittorrent_gitio::repo::Repo;
use gittorrent_net::swarm::Piece;

use crate::fetch;
use crate::local::{self, Downloading};

/// How large a pack has to be to share it with a git repo. Git never combines such
/// packs into one, and many small ones would slow it down.
const MIN_SHARED: u64 = 1_000_000;

/// Packs that were just downloaded. Others have to get them unchanged, but git
/// doesn't keep them that way. The files have no names, so nothing is left behind
/// if this is stopped.
pub struct Copies {
    data_dir: PathBuf,
    /// The pack that is still arriving.
    current: Option<File>,
    pub(crate) packs: Vec<(Manifest, File)>,
}

impl Copies {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            current: None,
            packs: Vec::new(),
        }
    }

    /// Takes the next piece of a download. The daemon has checked it.
    pub fn add(&mut self, piece: &Piece) -> io::Result<()> {
        let describe = |e| describe(e, "can't write to", &self.data_dir);
        let mut pack = match self.current.take() {
            Some(pack) => pack,
            None => tempfile::tempfile_in(&self.data_dir).map_err(describe)?,
        };
        match piece {
            Piece::Chunk(chunk) => {
                pack.write_all(chunk).map_err(describe)?;
                self.current = Some(pack);
            }
            Piece::EndOfPack => {
                pack.rewind()?;
                self.packs.push((Manifest::of(&pack)?, pack));
            }
        }
        Ok(())
    }

    fn has(&self, pack: PackId) -> bool {
        self.packs.iter().any(|(manifest, _)| manifest.id() == pack)
    }
}

/// What came of `seed`.
pub struct Seeded {
    /// Where this node serves the repo.
    pub address: OnionAddress,
    /// Whether this node didn't have the repo before.
    pub is_new: bool,
}

/// Whether this node lacks the repo, or has only an older state of it.
pub fn is_behind(data_dir: &Path, official: &State) -> bool {
    // What can't be read is a problem for `seed` to describe.
    let stored = Store::new(data_dir).state(official.repo);
    !matches!(stored, Ok(Some(state)) if state.number >= official.number)
}

/// Makes this node have the repo at `url` in its `official` state or a newer one,
/// which git has just got, and serve it. What isn't in `copies` or stored yet is downloaded.
pub fn seed(
    data_dir: &Path,
    url: &RepoUrl,
    official: &Records,
    mut copies: Copies,
) -> Result<Seeded, Box<dyn Error>> {
    let id = url.repo;
    let state = official.verify(id)?;
    let store = Store::new(data_dir);
    let mut is_new = false;
    loop {
        let old = store.records(id)?;
        if let Some(old) = &old
            && old.verify(id)?.number >= state.number
        {
            break;
        }
        complete(data_dir, &store, url, &state, &mut copies)?;
        if let Some(old) = old {
            if store.update(id, &old, official.state.clone(), &mut copies.packs)? {
                break;
            }
        } else {
            match store.add(id, official, &mut copies.packs, &url.peers) {
                Ok(()) => {
                    is_new = true;
                    break;
                }
                Err(error) if store.records(id)?.is_none() => return Err(error.into()),
                Err(_) => {}
            }
        }
        // Another command changed the repo at the same time, so look again.
    }

    store.set_fetched(id, official)?;
    let address = local::host(data_dir, id)?;
    let mut others = url.peers.clone();
    others.retain(|&peer| peer != address);
    if !others.is_empty() {
        store.replace_peers(id, &others)?;
    }
    Ok(Seeded { address, is_new })
}

/// Downloads the packs of a state that are neither stored nor in `copies`.
fn complete(
    data_dir: &Path,
    store: &Store,
    url: &RepoUrl,
    state: &State,
    copies: &mut Copies,
) -> Result<(), Box<dyn Error>> {
    let mut missing = Vec::new();
    for pack in fetch::new_packs(state, None) {
        if !copies.has(pack) && store.manifest(url.repo, pack)?.is_none() {
            missing.push(pack);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    if io::stderr().is_terminal() {
        eprintln!(
            "Getting the rest of the repo, so that others can get it from this computer. This takes a while if it is large..."
        );
    }
    local::download(data_dir, url.clone(), missing, |part| {
        if let Downloading::Piece(piece) = part {
            copies.add(&piece)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Lets a git repo use this node's file instead of its own pack at `path`, if both are
/// the same and large. If this fails, such as on another drive, it only takes up more
/// space.
pub fn share_pack(data_dir: &Path, id: RepoId, path: &Path) -> io::Result<bool> {
    if path.metadata()?.len() < MIN_SHARED {
        return Ok(false);
    }
    keep_pack(path, || Store::new(data_dir).share_pack(id, path))
}

/// Does the same for a pack that was made from what is in the git repo, which has that
/// in files of its own. Git deletes those when it cleans up.
pub fn share_new_pack(data_dir: &Path, repo: &Repo, id: RepoId, pack: PackId) -> io::Result<bool> {
    let stored = Store::new(data_dir).pack_path(id, pack);
    if stored.metadata()?.len() < MIN_SHARED {
        return Ok(false);
    }
    share_pack(data_dir, id, &repo.link_pack(&stored)?)
}

#[cfg(test)]
mod tests {
    use gittorrent_core::chunks::CHUNK_SIZE;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;

    use super::*;

    #[test]
    fn copies_have_the_same_bytes_as_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut copies = Copies::new(dir.path());
        let large = [vec![1; CHUNK_SIZE], vec![2; 10]];
        for chunk in &large {
            copies.add(&Piece::Chunk(chunk.clone())).unwrap();
        }
        let large = Manifest::of(&large.concat()[..]).unwrap().id();
        assert!(!copies.has(large));
        copies.add(&Piece::EndOfPack).unwrap();
        assert!(copies.has(large));

        copies.add(&Piece::Chunk(b"small".to_vec())).unwrap();
        copies.add(&Piece::EndOfPack).unwrap();
        // A pack without any chunks still counts.
        copies.add(&Piece::EndOfPack).unwrap();
        for contents in [&b"small"[..], b""] {
            assert!(copies.has(Manifest::of(contents).unwrap().id()));
        }
        assert_eq!(copies.packs.len(), 3);
        // Nothing is left behind if the download stops here.
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn says_where_copies_cant_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let error = Copies::new(&missing).add(&Piece::EndOfPack).unwrap_err();
        let expected = format!("can't write to {}", missing.display());
        assert!(error.to_string().contains(&expected), "{error}");
    }

    #[test]
    fn a_node_is_behind_until_it_has_the_official_state() {
        let dir = tempfile::tempdir().unwrap();
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let state = |number| State {
            repo: genesis.id(),
            number,
            default_branch: "refs/heads/main".to_owned(),
            refs: [("refs/heads/main".to_owned(), "a".repeat(40))].into(),
            packs: Vec::new(),
        };
        assert!(is_behind(dir.path(), &state(1)));
        let records = Records::new(&genesis, &state(2), &alice);
        let store = Store::new(dir.path());
        store.add(genesis.id(), &records, &mut [], &[]).unwrap();
        for (number, expected) in [(1, false), (2, false), (3, true)] {
            assert_eq!(is_behind(dir.path(), &state(number)), expected);
        }
    }
}
