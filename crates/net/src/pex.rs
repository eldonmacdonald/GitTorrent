//! Remembers who else shares each repo, so that a node doesn't depend on the
//! addresses in a URL. Nodes tell each other whom they know, and only an address that
//! answered is passed on, because anyone can make some up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_core::store::{KnownPeer, Store};

use crate::protocol::MAX_PEERS;

/// How many contacts of each kind a repo has. Those that are there already stay, so that
/// nobody can replace them all with their own.
const MAX_CONTACTS: usize = MAX_PEERS;

/// After this many failures in a row, a contact is forgotten. It announces itself when
/// it comes back.
const MAX_FAILURES: u32 = 3;

/// They are also kept on disk, without any times.
pub struct Contacts {
    store: Arc<Store>,
    repos: Mutex<HashMap<RepoId, Vec<Contact>>>,
}

#[derive(Debug, Clone)]
struct Contact {
    address: OnionAddress,
    /// Whether it ever answered for this repo.
    has_answered: bool,
    /// How often it couldn't be reached since it answered last.
    failures: u32,
}

impl Contacts {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            repos: Mutex::default(),
        }
    }

    /// Lists everyone who may share a repo, except this node. Those that are more likely
    /// to answer come first.
    pub fn all(&self, repo: RepoId) -> Vec<OnionAddress> {
        let mut contacts = self.with(repo, |contacts| contacts.clone());
        contacts.sort_by_key(|contact| (contact.failures, !contact.has_answered));
        let mut all: Vec<_> = contacts.iter().map(|contact| contact.address).collect();
        // The user named these, so they count even if they never answered.
        for source in self.store.peers(repo).unwrap_or_default() {
            if !all.contains(&source) {
                all.push(source);
            }
        }
        self.without_self(repo, all)
    }

    /// Lists at most `count` of them. Those whose turn was longest ago come first, so
    /// that everyone has a turn.
    pub fn next(&self, repo: RepoId, count: usize) -> Vec<OnionAddress> {
        let all = self.all(repo);
        let turn = self.with(repo, |contacts| {
            let turn = |peer: &OnionAddress| contacts.iter().position(|c| c.address == *peer);
            let mut all = all;
            // Those that aren't contacts yet never had one.
            all.sort_by_key(turn);
            all
        });
        turn.into_iter().take(count).collect()
    }

    /// Lists those that other nodes should hear of.
    pub fn to_share(&self, repo: RepoId) -> Vec<OnionAddress> {
        let shared = self.with(repo, |contacts| {
            let works = |contact: &&Contact| contact.has_answered && contact.failures == 0;
            let shared = contacts.iter().filter(works);
            shared.map(|contact| contact.address).collect()
        });
        self.without_self(repo, shared)
    }

    fn without_self(&self, repo: RepoId, mut peers: Vec<OnionAddress>) -> Vec<OnionAddress> {
        if let Ok(Some(own)) = self.store.address(repo) {
            peers.retain(|&peer| peer != own);
        }
        peers
    }

    /// Adds addresses that another node knows. Whether they work isn't clear yet.
    pub fn learn(&self, repo: RepoId, peers: &[OnionAddress]) {
        let peers = self.without_self(repo, peers.to_vec());
        self.with(repo, |contacts| {
            let before = contacts.len();
            for address in peers {
                let is_new = contacts.iter().all(|contact| contact.address != address);
                let others = contacts.iter().filter(|contact| !contact.has_answered);
                if is_new && others.count() < MAX_CONTACTS {
                    contacts.push(Contact {
                        address,
                        has_answered: false,
                        failures: 0,
                    });
                }
            }
            if contacts.len() > before {
                self.save_these(repo, contacts);
            }
        });
    }

    /// Whether it would be useful to find out if this address works.
    pub fn is_unsure(&self, repo: RepoId, peer: OnionAddress) -> bool {
        !self.to_share(repo).contains(&peer) && self.without_self(repo, vec![peer]) == [peer]
    }

    /// Remembers that this peer shares the repo and can be reached.
    pub fn answered(&self, repo: RepoId, peer: OnionAddress) {
        self.with(repo, |contacts| {
            let old = remove(contacts, peer);
            let is_new = !old.is_some_and(|old| old.has_answered);
            let known = contacts.iter().filter(|contact| contact.has_answered);
            if is_new && known.count() >= MAX_CONTACTS {
                return;
            }
            contacts.push(Contact {
                address: peer,
                has_answered: true,
                failures: 0,
            });
            if is_new {
                self.save_these(repo, contacts);
            }
        });
    }

    /// Remembers that this peer couldn't be reached, although another one could.
    pub fn missed(&self, repo: RepoId, peer: OnionAddress) {
        self.with(repo, |contacts| {
            let Some(mut contact) = remove(contacts, peer) else {
                return;
            };
            contact.failures += 1;
            if contact.failures < MAX_FAILURES {
                contacts.push(contact);
            } else {
                self.save_these(repo, contacts);
            }
        });
    }

    /// Forgets a peer that doesn't have the repo, or that misbehaves.
    pub fn remove(&self, repo: RepoId, peer: OnionAddress) {
        self.with(repo, |contacts| {
            if remove(contacts, peer).is_some() {
                self.save_these(repo, contacts);
            }
        });
    }

    /// Forgets everyone, since this node doesn't have the repo any more.
    pub fn forget(&self, repo: RepoId) {
        self.repos.lock().unwrap().remove(&repo);
    }

    /// Writes them to the disk. This is needed only once a repo was stored. Later changes
    /// are saved at once.
    pub fn save(&self, repo: RepoId) {
        self.with(repo, |contacts| self.save_these(repo, contacts));
    }

    fn save_these(&self, repo: RepoId, contacts: &[Contact]) {
        let known = contacts.iter().map(|contact| KnownPeer {
            address: contact.address,
            has_answered: contact.has_answered,
        });
        let known: Vec<_> = known.collect();
        // They are still in memory, and others tell about them again.
        if let Err(error) = self.store.set_known_peers(repo, &known) {
            eprintln!("can't remember who else shares the repo {repo}: {error}");
        }
    }

    fn with<T>(&self, repo: RepoId, action: impl FnOnce(&mut Vec<Contact>) -> T) -> T {
        let mut repos = self.repos.lock().unwrap();
        let contacts = repos.entry(repo).or_insert_with(|| {
            let known = self.store.known_peers(repo).unwrap_or_default();
            let contact = |known: KnownPeer| Contact {
                address: known.address,
                has_answered: known.has_answered,
                failures: 0,
            };
            known.into_iter().map(contact).collect()
        });
        action(contacts)
    }
}

fn remove(contacts: &mut Vec<Contact>, peer: OnionAddress) -> Option<Contact> {
    let index = contacts
        .iter()
        .position(|contact| contact.address == peer)?;
    Some(contacts.remove(index))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::{Genesis, Records, State};
    use tempfile::TempDir;

    use super::*;

    fn peer(number: usize) -> OnionAddress {
        OnionAddress::from_public_key([u8::try_from(number).unwrap(); 32])
    }

    /// A node that got a repo from the peer 1 and serves it at the address 0.
    struct Node {
        dir: TempDir,
        repo: RepoId,
    }

    impl Node {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
            let genesis = Genesis::generate(alice.public_key()).unwrap();
            let state = State {
                repo: genesis.id(),
                number: 1,
                default_branch: "refs/heads/main".to_owned(),
                refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
                packs: Vec::new(),
            };
            let records = Records::new(&genesis, &state, &alice);
            let store = Store::new(dir.path());
            store
                .add(state.repo, &records, &mut [], &[peer(1)])
                .unwrap();
            store.set_address(state.repo, peer(0)).unwrap();
            let repo = state.repo;
            Self { dir, repo }
        }

        /// What it knows after the daemon started.
        fn start(&self) -> Contacts {
            Contacts::new(Arc::new(Store::new(self.dir.path())))
        }
    }

    #[test]
    fn all_are_kept_after_a_restart_but_only_those_who_answered_are_passed_on() {
        let node = Node::new();
        let (contacts, repo) = (node.start(), node.repo);
        assert_eq!(contacts.all(repo), [peer(1)]);
        assert_eq!(contacts.to_share(repo), []);

        contacts.learn(repo, &[peer(2), peer(3), peer(2)]);
        assert_eq!(contacts.all(repo), [peer(2), peer(3), peer(1)]);
        assert_eq!(contacts.to_share(repo), []);
        assert!(contacts.is_unsure(repo, peer(3)));

        contacts.answered(repo, peer(3));
        contacts.answered(repo, peer(4));
        assert_eq!(contacts.to_share(repo), [peer(3), peer(4)]);
        assert!(!contacts.is_unsure(repo, peer(3)));
        assert_eq!(contacts.all(repo), [peer(3), peer(4), peer(2), peer(1)]);

        let contacts = node.start();
        assert_eq!(contacts.to_share(repo), [peer(3), peer(4)]);
        assert_eq!(contacts.all(repo), [peer(3), peer(4), peer(2), peer(1)]);
        assert!(contacts.is_unsure(repo, peer(2)));
    }

    #[test]
    fn a_node_isnt_its_own_peer() {
        let node = Node::new();
        let (contacts, repo) = (node.start(), node.repo);
        contacts.learn(repo, &[peer(0)]);
        contacts.answered(repo, peer(0));
        assert_eq!(contacts.all(repo), [peer(1)]);
        assert_eq!(contacts.next(repo, 9), [peer(1)]);
        assert_eq!(contacts.to_share(repo), []);
        assert!(!contacts.is_unsure(repo, peer(0)));
    }

    #[test]
    fn a_peer_that_is_gone_is_soon_not_passed_on_and_then_forgotten() {
        let node = Node::new();
        let (contacts, repo) = (node.start(), node.repo);
        contacts.answered(repo, peer(2));
        contacts.answered(repo, peer(3));
        contacts.missed(repo, peer(2));
        assert_eq!(contacts.to_share(repo), [peer(3)]);
        assert!(contacts.is_unsure(repo, peer(2)));
        assert_eq!(contacts.all(repo), [peer(3), peer(2), peer(1)]);

        // Answering once is enough to start again.
        contacts.missed(repo, peer(2));
        contacts.answered(repo, peer(2));
        assert_eq!(contacts.to_share(repo), [peer(3), peer(2)]);
        for _ in 0..MAX_FAILURES {
            contacts.missed(repo, peer(2));
        }
        assert_eq!(contacts.all(repo), [peer(3), peer(1)]);
        assert_eq!(node.start().all(repo), [peer(3), peer(1)]);

        contacts.remove(repo, peer(3));
        assert_eq!(node.start().all(repo), [peer(1)]);
        // The user named this one.
        for _ in 0..=MAX_FAILURES {
            contacts.missed(repo, peer(1));
        }
        assert_eq!(contacts.all(repo), [peer(1)]);
    }

    #[test]
    fn everyone_has_a_turn() {
        let node = Node::new();
        let (contacts, repo) = (node.start(), node.repo);
        for number in 1..=5 {
            contacts.answered(repo, peer(number));
        }
        let mut turns = Vec::new();
        for _ in 0..5 {
            for peer in contacts.next(repo, 2) {
                turns.push(peer);
                match turns.len() % 2 {
                    0 => contacts.answered(repo, peer),
                    _ => contacts.missed(repo, peer),
                }
            }
        }
        let expected: Vec<_> = (1..=5).chain(1..=5).map(peer).collect();
        assert_eq!(turns, expected);
    }

    #[test]
    fn nobody_can_push_out_those_who_are_known() {
        let node = Node::new();
        let (contacts, repo) = (node.start(), node.repo);
        contacts.answered(repo, peer(2));
        let many: Vec<_> = (3..200).map(peer).collect();
        contacts.learn(repo, &many);
        // Those from others, the one that answered, and the one from the URL.
        assert_eq!(contacts.all(repo).len(), MAX_CONTACTS + 2);
        for &peer in &many {
            contacts.answered(repo, peer);
        }
        let shared = contacts.to_share(repo);
        assert_eq!(shared.len(), MAX_CONTACTS);
        assert!(shared.contains(&peer(2)));
        assert_eq!(node.start().to_share(repo).len(), MAX_CONTACTS);
    }

    #[test]
    fn what_is_learned_before_a_repo_is_stored_is_kept() {
        let node = Node::new();
        let other = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::new(other.path()));
        let (contacts, repo) = (Contacts::new(store.clone()), node.repo);
        contacts.answered(repo, peer(2));
        contacts.learn(repo, &[peer(3)]);
        assert_eq!(store.repos().unwrap(), []);
        assert_eq!(contacts.all(repo), [peer(2), peer(3)]);

        let original = Store::new(node.dir.path());
        let records = original.records(repo).unwrap().unwrap();
        store.add(repo, &records, &mut [], &[peer(2)]).unwrap();
        contacts.save(repo);
        let known = store.known_peers(repo).unwrap();
        let known: Vec<_> = known.iter().map(|k| (k.address, k.has_answered)).collect();
        assert_eq!(known, [(peer(2), true), (peer(3), false)]);

        store.remove(repo).unwrap();
        contacts.forget(repo);
        assert_eq!(contacts.all(repo), []);
    }
}
