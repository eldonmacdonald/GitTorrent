//! The records that define a repo, and how to check them. The repo ID proves the
//! genesis record, which names the founder, whose signature proves the state,
//! which lists the packs.

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use data_encoding::HEXLOWER;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::chunks::PackId;
use crate::identity::Identity;

/// Signed along with every state, so that a signature made for another kind of
/// record can never pass as one for a state.
const STATE_CONTEXT: &[u8] = b"gittorrent state\0";

/// The BLAKE3 hash of a repo's genesis record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoId([u8; 32]);

impl RepoId {
    pub fn parse(text: &str) -> Option<Self> {
        let id = HEXLOWER.decode(text.as_bytes()).ok()?;
        Some(Self(id.try_into().ok()?))
    }
}

/// Writes the ID as 64 hexadecimal characters.
impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&HEXLOWER.encode(&self.0))
    }
}

/// A repo's first record, which never changes.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Genesis {
    founder: [u8; 32],
    /// Gives each of a founder's repos its own ID.
    random: [u8; 32],
}

impl Genesis {
    /// Starts a new repo.
    pub fn generate(founder: &Identity) -> io::Result<Self> {
        let mut random = [0; 32];
        getrandom::fill(&mut random)?;
        Ok(Self {
            founder: founder.public_key(),
            random,
        })
    }

    pub fn id(&self) -> RepoId {
        RepoId(blake3::hash(&self.encode()).into())
    }

    pub fn encode(&self) -> Vec<u8> {
        encode(self)
    }

    /// Returns `None` unless `bytes` are the genesis record of the repo `id`.
    pub fn decode(bytes: &[u8], id: RepoId) -> Option<Self> {
        decode(bytes).filter(|genesis: &Self| genesis.id() == id)
    }
}

/// What a repo officially contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub repo: RepoId,
    /// The full name of the branch that a clone checks out.
    pub default_branch: String,
    /// The full name of each branch and tag, with the hash of its git object.
    pub refs: BTreeMap<String, String>,
    /// Together, these have everything in the history of `refs`. Each one can
    /// build on what is in those before it.
    pub packs: Vec<PackId>,
}

impl State {
    /// Returns the signature, followed by the exact bytes that it covers.
    pub fn sign(&self, founder: &Identity) -> Vec<u8> {
        let state = encode(self);
        let signature = founder.sign(&[STATE_CONTEXT, &state].concat());
        [&signature[..], &state].concat()
    }

    /// Returns `None` unless `signed` is a valid state of the repo that
    /// `genesis` started, signed by its founder.
    pub fn verify(signed: &[u8], genesis: &Genesis) -> Option<Self> {
        let (signature, state) = signed.split_first_chunk()?;
        VerifyingKey::from_bytes(&genesis.founder)
            .ok()?
            .verify_strict(
                &[STATE_CONTEXT, state].concat(),
                &Signature::from_bytes(signature),
            )
            .ok()?;
        decode(state).filter(|state: &Self| state.repo == genesis.id() && state.is_valid())
    }

    /// A founder could sign anything, so this keeps out names and hashes that
    /// git would never use, and that could mislead it or the terminal.
    fn is_valid(&self) -> bool {
        let is_name = |name: &str| {
            (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
                && !name.contains(|c: char| c.is_control() || c == ' ')
        };
        let is_hash = |hash: &str| {
            [40, 64].contains(&hash.len()) && hash.bytes().all(|c| b"0123456789abcdef".contains(&c))
        };
        self.default_branch.starts_with("refs/heads/")
            && self.refs.contains_key(&self.default_branch)
            && self
                .refs
                .iter()
                .all(|(name, hash)| is_name(name) && is_hash(hash))
    }
}

/// A repo's records, exactly as they are stored and sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Records {
    pub genesis: Vec<u8>,
    /// What `State::sign` returned.
    pub state: Vec<u8>,
}

/// The first record that isn't genuine.
#[derive(Debug, PartialEq, Eq)]
pub enum BadRecord {
    Genesis,
    State,
}

impl Records {
    /// Checks that these belong to the repo `id`, and returns its state.
    pub fn verify(&self, id: RepoId) -> Result<State, BadRecord> {
        let genesis = Genesis::decode(&self.genesis, id).ok_or(BadRecord::Genesis)?;
        State::verify(&self.state, &genesis).ok_or(BadRecord::State)
    }
}

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Genesis => "the genesis record doesn't match the repo ID",
            Self::State => "the state isn't a valid one signed by the repo's founder",
        })
    }
}

impl std::error::Error for BadRecord {}

pub(crate) fn encode(record: &impl Serialize) -> Vec<u8> {
    postcard::to_allocvec(record).expect("every record can be encoded")
}

/// Refuses extra bytes after the record, which postcard would ignore.
pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    match postcard::take_from_bytes(bytes) {
        Ok((record, [])) => Some(record),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunks::Manifest;
    use crate::identity::Nickname;

    fn identity() -> Identity {
        Identity::generate(Nickname::parse("alice").unwrap()).unwrap()
    }

    fn state(repo: RepoId) -> State {
        State {
            repo,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([
                ("refs/heads/main".to_owned(), "a".repeat(40)),
                ("refs/tags/v1".to_owned(), "b".repeat(40)),
            ]),
            packs: vec![Manifest::of(&b"pack"[..]).unwrap().id()],
        }
    }

    #[test]
    fn repo_id_is_the_blake3_hash_of_the_founders_key_and_the_random_value() {
        let genesis = Genesis {
            founder: [1; 32],
            random: [2; 32],
        };
        // Computed with b3sum.
        assert_eq!(
            genesis.id().to_string(),
            "8d67bc7836d128b108be2c965538f37bbcee3e7503e35e58fbb0446432e05206"
        );
    }

    #[test]
    fn each_repo_of_a_founder_has_its_own_id() {
        let alice = identity();
        assert_ne!(
            Genesis::generate(&alice).unwrap().id(),
            Genesis::generate(&alice).unwrap().id()
        );
    }

    #[test]
    fn a_repo_id_is_written_as_64_hexadecimal_characters() {
        let text = "ab".repeat(32);
        assert_eq!(RepoId::parse(&text), Some(RepoId([0xab; 32])));
        assert_eq!(RepoId([0xab; 32]).to_string(), text);
        for bad in [
            &text[1..],
            &format!("{text}ab"),
            &text.to_uppercase(),
            &text.replace('a', "g"),
        ] {
            assert_eq!(RepoId::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_genesis_record_must_match_the_repo_id() {
        let genesis = Genesis::generate(&identity()).unwrap();
        let bytes = genesis.encode();
        assert_eq!(Genesis::decode(&bytes, genesis.id()).unwrap(), genesis);

        for i in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[i] ^= 1;
            assert_eq!(Genesis::decode(&changed, genesis.id()), None, "byte {i}");
        }
        assert_eq!(Genesis::decode(&bytes[1..], genesis.id()), None);
        let longer = [&bytes[..], &[0]].concat();
        assert_eq!(Genesis::decode(&longer, genesis.id()), None);
    }

    #[test]
    fn a_signed_state_gives_back_the_state() {
        let alice = identity();
        let genesis = Genesis::generate(&alice).unwrap();
        let state = state(genesis.id());
        assert_eq!(State::verify(&state.sign(&alice), &genesis), Some(state));
    }

    #[test]
    fn refuses_a_changed_state() {
        let alice = identity();
        let genesis = Genesis::generate(&alice).unwrap();
        let signed = state(genesis.id()).sign(&alice);
        for i in 0..signed.len() {
            let mut changed = signed.clone();
            changed[i] ^= 1;
            assert_eq!(State::verify(&changed, &genesis), None, "byte {i}");
        }
        for length in [0, 63, 64, signed.len() - 1] {
            let cut = &signed[..length];
            assert_eq!(State::verify(cut, &genesis), None, "{length} bytes");
        }
    }

    #[test]
    fn refuses_a_state_signed_by_someone_else() {
        let genesis = Genesis::generate(&identity()).unwrap();
        let forged = state(genesis.id()).sign(&identity());
        assert_eq!(State::verify(&forged, &genesis), None);
    }

    #[test]
    fn refuses_a_state_of_the_founders_other_repo() {
        let alice = identity();
        let genesis = Genesis::generate(&alice).unwrap();
        let other = Genesis::generate(&alice).unwrap();
        let signed = state(other.id()).sign(&alice);
        assert_eq!(State::verify(&signed, &genesis), None);
    }

    #[test]
    fn refuses_a_signature_made_for_another_kind_of_record() {
        let alice = identity();
        let genesis = Genesis::generate(&alice).unwrap();
        let state = encode(&state(genesis.id()));
        let signed = [&alice.sign(&state)[..], &state].concat();
        assert_eq!(State::verify(&signed, &genesis), None);
    }

    #[test]
    fn refuses_names_and_hashes_that_git_would_never_use() {
        let alice = identity();
        let genesis = Genesis::generate(&alice).unwrap();
        let signed = |change: &dyn Fn(&mut State)| {
            let mut state = state(genesis.id());
            change(&mut state);
            State::verify(&state.sign(&alice), &genesis)
        };
        let with_ref = |name: &str, hash: &str| {
            signed(&|state| {
                state.refs.insert(name.to_owned(), hash.to_owned());
            })
        };

        let hash = "c".repeat(40);
        assert!(with_ref("refs/heads/a/b-ü", &hash).is_some());
        assert!(with_ref("refs/heads/a", &"c".repeat(64)).is_some());
        for name in [
            "main",
            "refs/notes/commits",
            "refs/heads/a b",
            "refs/heads/a\nrefs/heads/b",
            "refs/tags/\u{1b}[2J",
        ] {
            assert_eq!(with_ref(name, &hash), None, "{name:?}");
        }
        for hash in ["", "abc", &"g".repeat(40), &"C".repeat(40), &"c".repeat(41)] {
            assert_eq!(with_ref("refs/heads/a", hash), None, "{hash:?}");
        }
        for default in ["refs/heads/missing", "refs/tags/v1"] {
            let state = signed(&|state| state.default_branch = default.to_owned());
            assert_eq!(state, None, "{default}");
        }
    }

    #[test]
    fn records_say_which_one_is_wrong() {
        let alice = identity();
        let genesis = Genesis::generate(&alice).unwrap();
        let state = state(genesis.id());
        let good = Records {
            genesis: genesis.encode(),
            state: state.sign(&alice),
        };
        assert_eq!(good.verify(genesis.id()), Ok(state));

        let other = Genesis::generate(&alice).unwrap();
        assert_eq!(good.verify(other.id()), Err(BadRecord::Genesis));
        let mut bad = good.clone();
        bad.genesis[0] ^= 1;
        assert_eq!(bad.verify(genesis.id()), Err(BadRecord::Genesis));
        let mut bad = good;
        bad.state[0] ^= 1;
        assert_eq!(bad.verify(genesis.id()), Err(BadRecord::State));
    }
}
