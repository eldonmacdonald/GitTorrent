//! What this node remembers about the repos that it cloned from others. Each is a
//! file named after the repo's ID.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::files::{create_private_dir, describe, write_private};
use crate::onion::OnionAddress;
use crate::records::{Records, RepoId, decode, encode};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cloned {
    /// The newest ones that this node has seen.
    pub records: Records,
    /// Where it got them.
    pub peers: Vec<OnionAddress>,
}

pub struct Clones {
    dir: PathBuf,
}

impl Clones {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("clones"),
        }
    }

    fn path(&self, id: RepoId) -> PathBuf {
        self.dir.join(id.to_string())
    }

    /// Remembers a repo. Its records must be genuine, and don't replace newer ones.
    pub fn save(&self, id: RepoId, mut clone: Cloned) -> io::Result<()> {
        // What is damaged is worth replacing.
        if let Ok(Some(old)) = self.load(id) {
            let number = |clone: &Cloned| clone.records.verify(id).map_or(0, |state| state.number);
            if number(&old) > number(&clone) {
                clone.records = old.records.clone();
            }
            if old == clone {
                return Ok(());
            }
        }
        let path = self.path(id);
        create_private_dir(&self.dir)
            .and_then(|()| write_private(&path, &encode(&clone)))
            .map_err(|e| describe(e, "can't write", &path))
    }

    /// Reads a repo and checks its records, or returns `None` if this node didn't
    /// clone it.
    pub fn load(&self, id: RepoId) -> io::Result<Option<Cloned>> {
        let path = self.path(id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(describe(e, "can't read", &path)),
        };
        match decode(&bytes).filter(|clone: &Cloned| clone.records.verify(id).is_ok()) {
            Some(clone) => Ok(Some(clone)),
            None => Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{} is damaged. Delete it, then clone the repo again",
                    path.display()
                ),
            )),
        }
    }

    /// Lists the repos that this node cloned.
    pub fn repos(&self) -> io::Result<Vec<RepoId>> {
        let describe = |e| describe(e, "can't read", &self.dir);
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(describe(e)),
        };
        let mut repos = Vec::new();
        for entry in entries {
            // Anything else is a temporary file that a crash left behind.
            let name = entry.map_err(describe)?.file_name();
            repos.extend(name.to_str().and_then(RepoId::parse));
        }
        Ok(repos)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::identity::{Identity, Nickname};
    use crate::records::{Genesis, State};

    /// The same new repo at each of these state numbers.
    fn versions(numbers: &[u64]) -> (RepoId, Vec<Records>) {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let records = numbers.iter().map(|&number| {
            let state = State {
                repo: genesis.id(),
                number,
                default_branch: "refs/heads/main".to_owned(),
                refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
                packs: Vec::new(),
            };
            Records::new(&genesis, &state, &alice)
        });
        (genesis.id(), records.collect())
    }

    fn peer(byte: u8) -> OnionAddress {
        OnionAddress::from_public_key([byte; 32])
    }

    #[test]
    fn remembers_the_newest_state_and_the_last_peers() {
        let data_dir = tempfile::tempdir().unwrap();
        let clones = Clones::new(data_dir.path());
        assert_eq!(clones.repos().unwrap(), []);
        let (id, records) = versions(&[1, 2]);
        assert_eq!(clones.load(id).unwrap(), None);

        for (sent, from, newest) in [(0, 1, 0), (1, 1, 1), (0, 2, 1)] {
            let clone = |version: usize| Cloned {
                records: records[version].clone(),
                peers: vec![peer(from)],
            };
            clones.save(id, clone(sent)).unwrap();
            assert_eq!(clones.load(id).unwrap(), Some(clone(newest)));
        }
        fs::write(clones.dir.join(".tmpAbC123"), "").unwrap();
        assert_eq!(clones.repos().unwrap(), [id]);

        for (path, mode) in [(clones.dir.clone(), 0o700), (clones.path(id), 0o600)] {
            let permissions = fs::metadata(path).unwrap().permissions();
            assert_eq!(permissions.mode() & 0o777, mode);
        }
    }

    #[test]
    fn a_damaged_one_is_reported_and_can_be_replaced() {
        let data_dir = tempfile::tempdir().unwrap();
        let clones = Clones::new(data_dir.path());
        let (id, mut records) = versions(&[1]);
        let clone = Cloned {
            records: records.remove(0),
            peers: vec![peer(1)],
        };
        clones.save(id, clone.clone()).unwrap();
        let mut bytes = fs::read(clones.path(id)).unwrap();
        bytes[1] ^= 1;
        fs::write(clones.path(id), bytes).unwrap();
        let error = clones.load(id).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);

        clones.save(id, clone.clone()).unwrap();
        assert_eq!(clones.load(id).unwrap(), Some(clone));
    }
}
