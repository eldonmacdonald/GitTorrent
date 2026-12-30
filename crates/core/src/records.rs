//! The records that define a repo, and how to check them. The repo ID proves the
//! genesis record, which names the founder, whose signature proves the membership
//! record. That names the maintainers, one of whose signatures proves the state,
//! which lists the packs.

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use data_encoding::HEXLOWER;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::chunks::PackId;
use crate::identity::{Identity, PublicKey};

/// Signed along with every record of that kind, so that a signature made for
/// another kind can never pass as one for it.
const MEMBERSHIP_CONTEXT: &[u8] = b"gittorrent membership\0";
const STATE_CONTEXT: &[u8] = b"gittorrent state\0";

/// The BLAKE3 hash of a repo's genesis record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Genesis {
    pub founder: PublicKey,
    /// Gives each of a founder's repos its own ID.
    pub random: [u8; 32],
}

impl Genesis {
    /// Starts a new repo.
    pub fn generate(founder: PublicKey) -> io::Result<Self> {
        let mut random = [0; 32];
        getrandom::fill(&mut random)?;
        Ok(Self { founder, random })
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

/// Who may sign a repo's states.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    pub repo: RepoId,
    /// Always includes the founder.
    pub maintainers: Vec<PublicKey>,
}

impl Membership {
    /// Returns the signature, followed by the exact bytes that it covers.
    pub fn sign(&self, founder: &Identity) -> Vec<u8> {
        sign(self, MEMBERSHIP_CONTEXT, founder)
    }

    /// Returns `None` unless `signed` is a valid membership record of the repo
    /// that `genesis` started, signed by its founder.
    pub fn verify(signed: &[u8], genesis: &Genesis) -> Option<Self> {
        let (_, membership): (_, Self) = verify(signed, MEMBERSHIP_CONTEXT, &[genesis.founder])?;
        let is_valid =
            membership.repo == genesis.id() && membership.maintainers.contains(&genesis.founder);
        is_valid.then_some(membership)
    }
}

/// What a repo officially contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub repo: RepoId,
    /// 1 for a new repo, and one more for each state after that.
    pub number: u64,
    /// The full name of the branch that a clone checks out.
    pub default_branch: String,
    /// The full name of each branch and tag, with the hash of its git object.
    pub refs: BTreeMap<String, String>,
    /// Together, these have everything in the history of `refs`. Each new state
    /// adds what the one before it doesn't have, so the same pack can be listed
    /// twice. A pack can build on what is in those before it.
    pub packs: Vec<PackId>,
}

impl State {
    /// Returns the signature, followed by the exact bytes that it covers.
    pub fn sign(&self, maintainer: &Identity) -> Vec<u8> {
        sign(self, STATE_CONTEXT, maintainer)
    }

    /// Returns `None` unless `signed` is a valid state of the repo that
    /// `membership` belongs to, signed by one of its maintainers.
    pub fn verify(signed: &[u8], membership: &Membership) -> Option<Self> {
        Self::verify_signer(signed, membership).map(|(_, state)| state)
    }

    /// Like `verify`, but also returns who signed it.
    fn verify_signer(signed: &[u8], membership: &Membership) -> Option<(PublicKey, Self)> {
        verify(signed, STATE_CONTEXT, &membership.maintainers)
            .filter(|(_, state): &(_, Self)| state.repo == membership.repo && state.is_valid())
    }

    /// Whether a state can contain something with this full name: only branches
    /// and tags. This also keeps out names that git would never use, and that
    /// could mislead it or the terminal.
    pub fn can_contain(name: &str) -> bool {
        (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
            && !name.contains(|c: char| c.is_control() || c == ' ')
    }

    /// A maintainer could sign anything, so this checks every name and hash.
    fn is_valid(&self) -> bool {
        let is_hash = |hash: &str| {
            [40, 64].contains(&hash.len()) && hash.bytes().all(|c| b"0123456789abcdef".contains(&c))
        };
        self.number > 0
            && self.default_branch.starts_with("refs/heads/")
            && self.refs.contains_key(&self.default_branch)
            && self
                .refs
                .iter()
                .all(|(name, hash)| Self::can_contain(name) && is_hash(hash))
    }
}

/// A repo's records, exactly as they are stored and sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Records {
    pub genesis: Vec<u8>,
    /// What `Membership::sign` returned.
    pub membership: Vec<u8>,
    /// What `State::sign` returned.
    pub state: Vec<u8>,
}

/// What a repo's records prove.
#[derive(Debug, PartialEq, Eq)]
pub struct Proven {
    pub founder: PublicKey,
    /// Those who may sign the next state.
    pub maintainers: Vec<PublicKey>,
    pub state: State,
    /// The maintainer who signed the state.
    pub signer: PublicKey,
}

/// The first record that isn't genuine.
#[derive(Debug, PartialEq, Eq)]
pub enum BadRecord {
    Genesis,
    Membership,
    State,
}

impl Records {
    /// Those of a new repo, where only the founder is a maintainer.
    pub fn new(genesis: &Genesis, state: &State, founder: &Identity) -> Self {
        let membership = Membership {
            repo: genesis.id(),
            maintainers: vec![genesis.founder],
        };
        Self {
            genesis: genesis.encode(),
            membership: membership.sign(founder),
            state: state.sign(founder),
        }
    }

    /// How many bytes they take up together.
    pub fn size(&self) -> usize {
        self.genesis.len() + self.membership.len() + self.state.len()
    }

    /// Checks that these belong to the repo `id`, and returns its state.
    pub fn verify(&self, id: RepoId) -> Result<State, BadRecord> {
        self.prove(id).map(|proven| proven.state)
    }

    /// Like `verify`, but also returns who the founder and the signer are.
    pub fn prove(&self, id: RepoId) -> Result<Proven, BadRecord> {
        let genesis = Genesis::decode(&self.genesis, id).ok_or(BadRecord::Genesis)?;
        let membership =
            Membership::verify(&self.membership, &genesis).ok_or(BadRecord::Membership)?;
        let (signer, state) =
            State::verify_signer(&self.state, &membership).ok_or(BadRecord::State)?;
        Ok(Proven {
            founder: genesis.founder,
            maintainers: membership.maintainers,
            state,
            signer,
        })
    }
}

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Genesis => "the genesis record doesn't match the repo ID",
            Self::Membership => {
                "the membership record isn't a valid one signed by the repo's founder"
            }
            Self::State => "the state isn't a valid one signed by a maintainer of the repo",
        })
    }
}

impl std::error::Error for BadRecord {}

/// Returns the signature, followed by the encoded record.
fn sign(record: &impl Serialize, context: &[u8], signer: &Identity) -> Vec<u8> {
    let record = encode(record);
    let signature = signer.sign(&[context, &record].concat());
    [&signature[..], &record].concat()
}

/// Reads what `sign` returned, if one of `signers` signed it. Returns which one.
fn verify<T: DeserializeOwned>(
    signed: &[u8],
    context: &[u8],
    signers: &[PublicKey],
) -> Option<(PublicKey, T)> {
    let (signature, record) = signed.split_first_chunk()?;
    let message = [context, record].concat();
    let signer = signers
        .iter()
        .find(|signer| signer.has_signed(&message, signature))?;
    Some((*signer, decode(record)?))
}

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

    /// What proves the states of a new repo.
    fn membership(genesis: &Genesis) -> Membership {
        Membership {
            repo: genesis.id(),
            maintainers: vec![genesis.founder],
        }
    }

    fn state(repo: RepoId) -> State {
        State {
            repo,
            number: 1,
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
            founder: decode(&[1; 32]).unwrap(),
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
            Genesis::generate(alice.public_key()).unwrap().id(),
            Genesis::generate(alice.public_key()).unwrap().id()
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
        let genesis = Genesis::generate(identity().public_key()).unwrap();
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
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let state = state(genesis.id());
        let membership = membership(&genesis);
        assert_eq!(State::verify(&state.sign(&alice), &membership), Some(state));
    }

    #[test]
    fn only_the_founder_can_name_maintainers() {
        let (alice, bob) = (identity(), identity());
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let mut membership = membership(&genesis);
        membership.maintainers.push(bob.public_key());
        let signed = membership.sign(&alice);
        assert_eq!(
            Membership::verify(&signed, &genesis),
            Some(membership.clone())
        );
        assert_eq!(Membership::verify(&membership.sign(&bob), &genesis), None);

        // Both can sign states now, but nobody else can.
        let state = state(genesis.id());
        for maintainer in [&alice, &bob] {
            let signed = state.sign(maintainer);
            assert_eq!(State::verify(&signed, &membership), Some(state.clone()));
        }
        let forged = state.sign(&identity());
        assert_eq!(State::verify(&forged, &membership), None);
    }

    #[test]
    fn refuses_a_changed_or_wrong_membership_record() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let signed = membership(&genesis).sign(&alice);
        for i in 0..signed.len() {
            let mut changed = signed.clone();
            changed[i] ^= 1;
            assert_eq!(Membership::verify(&changed, &genesis), None, "byte {i}");
        }

        let of_other_repo = membership(&Genesis::generate(alice.public_key()).unwrap());
        let without_founder = Membership {
            repo: genesis.id(),
            maintainers: vec![identity().public_key()],
        };
        for wrong in [of_other_repo, without_founder] {
            assert_eq!(Membership::verify(&wrong.sign(&alice), &genesis), None);
        }
    }

    #[test]
    fn refuses_a_changed_state() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let membership = membership(&genesis);
        let signed = state(genesis.id()).sign(&alice);
        for i in 0..signed.len() {
            let mut changed = signed.clone();
            changed[i] ^= 1;
            assert_eq!(State::verify(&changed, &membership), None, "byte {i}");
        }
        for length in [0, 63, 64, signed.len() - 1] {
            let cut = &signed[..length];
            assert_eq!(State::verify(cut, &membership), None, "{length} bytes");
        }
    }

    #[test]
    fn refuses_a_state_signed_by_someone_else() {
        let genesis = Genesis::generate(identity().public_key()).unwrap();
        let forged = state(genesis.id()).sign(&identity());
        assert_eq!(State::verify(&forged, &membership(&genesis)), None);
    }

    #[test]
    fn refuses_a_state_of_the_founders_other_repo() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let other = Genesis::generate(alice.public_key()).unwrap();
        let signed = state(other.id()).sign(&alice);
        assert_eq!(State::verify(&signed, &membership(&genesis)), None);
    }

    #[test]
    fn refuses_a_signature_made_for_another_kind_of_record() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let state = state(genesis.id());
        for context in [&b""[..], MEMBERSHIP_CONTEXT] {
            let signed = sign(&state, context, &alice);
            assert_eq!(State::verify(&signed, &membership(&genesis)), None);
        }
        let signed = sign(&membership(&genesis), STATE_CONTEXT, &alice);
        assert_eq!(Membership::verify(&signed, &genesis), None);
    }

    #[test]
    fn refuses_names_and_hashes_that_git_would_never_use() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let signed = |change: &dyn Fn(&mut State)| {
            let mut state = state(genesis.id());
            change(&mut state);
            State::verify(&state.sign(&alice), &membership(&genesis))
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
    fn refuses_a_state_without_a_number() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let mut state = state(genesis.id());
        state.number = 0;
        assert_eq!(
            State::verify(&state.sign(&alice), &membership(&genesis)),
            None
        );
    }

    #[test]
    fn records_prove_who_founded_the_repo_and_who_signed_the_state() {
        let (alice, bob) = (identity(), identity());
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let mut membership = membership(&genesis);
        membership.maintainers.push(bob.public_key());
        let mut state = state(genesis.id());
        state.number = 7;
        for signer in [&alice, &bob] {
            let records = Records {
                genesis: genesis.encode(),
                membership: membership.sign(&alice),
                state: state.sign(signer),
            };
            let proven = Proven {
                founder: alice.public_key(),
                maintainers: vec![alice.public_key(), bob.public_key()],
                state: state.clone(),
                signer: signer.public_key(),
            };
            assert_eq!(records.prove(genesis.id()), Ok(proven));
        }
    }

    #[test]
    fn records_say_which_one_is_wrong() {
        let alice = identity();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let state = state(genesis.id());
        let good = Records::new(&genesis, &state, &alice);
        assert_eq!(good.verify(genesis.id()), Ok(state));

        let other = Genesis::generate(alice.public_key()).unwrap();
        assert_eq!(good.verify(other.id()), Err(BadRecord::Genesis));
        let mut bad = good.clone();
        bad.genesis[0] ^= 1;
        assert_eq!(bad.verify(genesis.id()), Err(BadRecord::Genesis));
        let mut bad = good.clone();
        bad.membership[0] ^= 1;
        assert_eq!(bad.verify(genesis.id()), Err(BadRecord::Membership));
        let mut bad = good;
        bad.state[0] ^= 1;
        assert_eq!(bad.verify(genesis.id()), Err(BadRecord::State));
    }
}
