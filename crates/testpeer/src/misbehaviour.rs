//! Everything that the test peer can do wrong.

use clap::ValueEnum;
use data_encoding::HEXLOWER;
use gittorrent_core::chunks::{CHUNK_SIZE, PackId};
use gittorrent_core::identity::{Identity, Nickname};
use gittorrent_core::records::{Genesis, Membership, Patch, PatchId, State};
use serde::Serialize;

use crate::Repo;
use crate::patch::{self, REVEALING, TITLE};
use crate::readable::{decode, split_signed};

/// Each of these changes one thing about what the test peer serves. It can't sign
/// for anyone else, so the old signatures stay, or it signs with a key of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Misbehaviour {
    ChangedGenesis,
    ChangedMembership,
    ChangedState,
    ChangedManifest,
    ChangedChunk,
    ForgedState,
    IpAddressPeer,
    CorruptedChunks,
    OversizedManifest,
    OversizedChunk,
    OldState,
    ChangedPatch,
    RevealingPatch,
    ConfusingPatch,
    KeptOffers,
}

/// An address that is reserved for documentation, so nobody has it.
const IP_ADDRESS: &str = "192.0.2.1:9418";

/// Nobody can choose this nickname with GitTorrent itself. In a terminal, this and the title
/// would change colors, ring, clear the screen, and replace or reorder text.
const CONFUSING_NICKNAME: &str = "\u{1b}[31mAlice\u{7}\u{1b}[0m";
const CONFUSING_TITLE: &str = "Hidden\r\u{1b}[2J\u{1b}[HShown\u{202e}txet";

/// Twice as much as other nodes accept.
const OVERSIZED_MANIFEST: u32 = 32 * 1024 * 1024;
const OVERSIZED_CHUNK: u32 = 2 * CHUNK_SIZE as u32;

/// What makes a repo differ from the genuine one.
pub(crate) struct Change {
    pub part: Part,
    pub description: String,
    /// If this is set, the part is offered with this many bytes, instead of being sent.
    pub offers: Option<u32>,
}

impl Change {
    /// Whether this is what another node asked for.
    pub fn affects(&self, asked: &Part) -> bool {
        match self.part {
            Part::AnyManifest => matches!(asked, Part::Manifest(_)),
            Part::AnyChunk => matches!(asked, Part::Chunk(..)),
            _ => self.part == *asked,
        }
    }
}

/// A part of a repo that other nodes ask for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Records,
    Manifest(PackId),
    Chunk(PackId, usize),
    Peers,
    Patch(PatchId),
    /// What is wrong is that nobody gets it, whatever they ask for.
    Nothing,
    /// Whichever one is asked for. With an honest peer around, nobody may ask this one for
    /// a certain manifest or chunk.
    AnyManifest,
    AnyChunk,
}

/// Lists every kind of misbehaviour, and the story that uses it.
pub fn list() -> String {
    let mut list = format!("{:<20}{:<7}{}\n", "Name", "Story", "What it sends");
    for misbehaviour in Misbehaviour::value_variants() {
        let (story, sends) = misbehaviour.explain();
        list += &format!("{:<20}{story:<7}{sends}\n", misbehaviour.name());
    }
    list
}

impl Misbehaviour {
    pub fn name(self) -> String {
        let value = self.to_possible_value().expect("none is skipped");
        value.get_name().to_owned()
    }

    fn explain(self) -> (&'static str, &'static str) {
        match self {
            Self::ChangedGenesis => ("US-44", "a genesis record with another founder"),
            Self::ChangedMembership => ("US-44", "a membership record with one more maintainer"),
            Self::ChangedState => ("US-44", "a state with another commit on the default branch"),
            Self::ChangedManifest => ("US-44", "a manifest with another hash for the last chunk"),
            Self::ChangedChunk => ("US-44", "a last chunk with one changed byte"),
            Self::ForgedState => ("US-04", "a newer state signed by someone else"),
            Self::IpAddressPeer => ("US-09", "a list of other peers with an IP address in it"),
            Self::CorruptedChunks => ("US-11", "only chunks with one changed byte"),
            Self::OversizedManifest => ("US-11", "a manifest over the size limit"),
            Self::OversizedChunk => ("US-11", "a chunk over the size limit"),
            Self::OldState => ("US-12", "the state from when it started, even if it is old"),
            Self::ChangedPatch => ("US-14", "a patch with another title than its author signed"),
            Self::RevealingPatch => ("US-14", "a patch that shows a name, email and exact time"),
            Self::ConfusingPatch => ("US-15", "control characters in a nickname and title"),
            Self::KeptOffers => (
                "US-29",
                "nothing of the updates and patches that it was given",
            ),
        }
    }

    /// Changes the repo that the test peer serves.
    pub(crate) fn apply(self, repo: &mut Repo) -> Result<Change, String> {
        let mut offers = None;
        let records = &mut repo.records;
        let unreadable = "can't read the repo's records";
        let (part, description) = match self {
            Self::ChangedGenesis => {
                let mut genesis: Genesis = decode(&records.genesis).ok_or(unreadable)?;
                let old = genesis.founder;
                genesis.founder = stranger()?.public_key();
                records.genesis = genesis.encode();
                let new = genesis.founder;
                let description =
                    format!("a changed genesis record: the founder is {new} instead of {old}");
                (Part::Records, description)
            }
            Self::ChangedMembership => {
                let new = stranger()?.public_key();
                change_signed(&mut records.membership, |membership: &mut Membership| {
                    membership.maintainers.push(new);
                })
                .ok_or(unreadable)?;
                let description = format!(
                    "a changed membership record: {new} is a maintainer too, under the founder's old signature"
                );
                (Part::Records, description)
            }
            Self::ChangedState => {
                let mut moved = String::new();
                change_signed(&mut records.state, |state: &mut State| {
                    moved = move_default_branch(state);
                })
                .ok_or(unreadable)?;
                let description = format!("a changed state: {moved}, under the old signature");
                (Part::Records, description)
            }
            Self::ForgedState => {
                let (_, mut state): (_, State) = split_signed(&records.state).ok_or(unreadable)?;
                let forger = stranger()?;
                state.number += 1;
                let moved = move_default_branch(&mut state);
                records.state = state.sign(&forger);
                let description = format!(
                    "a forged state: number {}, where {moved}, signed by {}, who isn't a maintainer",
                    state.number,
                    forger.public_key()
                );
                (Part::Records, description)
            }
            Self::ChangedManifest => {
                let pack = repo.packs.last_mut().ok_or("the repo has no packs")?;
                let unreadable = "can't read the pack's manifest";
                let mut hashes: Vec<[u8; 32]> =
                    decode(&pack.manifest.encode()).ok_or(unreadable)?;
                let last = hashes.last_mut().ok_or("the pack is empty")?;
                let old = HEXLOWER.encode(last);
                last[0] ^= 1;
                let new = HEXLOWER.encode(last);
                pack.manifest = decode(&encode(&hashes)).ok_or(unreadable)?;
                let description = format!(
                    "a changed manifest: the hash of chunk {} is {new} instead of {old}",
                    hashes.len()
                );
                (Part::Manifest(pack.id), description)
            }
            Self::ChangedChunk => {
                let pack = repo.packs.last_mut().ok_or("the repo has no packs")?;
                let count = pack.content.len().div_ceil(CHUNK_SIZE);
                let last = pack.content.last_mut().ok_or("the pack is empty")?;
                let old = *last;
                *last ^= 1;
                let description = format!(
                    "a changed chunk: the last byte of chunk {count} of {count} is {last:#04x} instead of {old:#04x}"
                );
                (Part::Chunk(pack.id, count - 1), description)
            }
            Self::IpAddressPeer => {
                repo.peers.push(IP_ADDRESS.to_owned());
                let description = format!("a list of peers with the IP address {IP_ADDRESS} in it");
                (Part::Peers, description)
            }
            Self::CorruptedChunks => {
                for pack in &mut repo.packs {
                    let chunks = pack.content.chunks_mut(CHUNK_SIZE);
                    chunks.for_each(|chunk| chunk[0] ^= 1);
                }
                let description = "a corrupted chunk: its first byte is changed".to_owned();
                (Part::AnyChunk, description)
            }
            Self::OversizedManifest => {
                offers = Some(OVERSIZED_MANIFEST);
                let description = format!(
                    "the length of an oversized manifest: {} MiB",
                    OVERSIZED_MANIFEST / 1024 / 1024
                );
                (Part::AnyManifest, description)
            }
            Self::OversizedChunk => {
                offers = Some(OVERSIZED_CHUNK);
                let description = format!(
                    "the length of an oversized chunk: {} KiB",
                    OVERSIZED_CHUNK / 1024
                );
                (Part::AnyChunk, description)
            }
            // The signature of an old state is genuine, so nothing has to change. This never
            // gets a newer one.
            Self::OldState => {
                let (_, state): (_, State) = split_signed(&records.state).ok_or(unreadable)?;
                let description = format!(
                    "the state from when this peer started: number {}",
                    state.number
                );
                (Part::Records, description)
            }
            // Without the change, others would accept this one.
            Self::ChangedPatch => {
                let author = stranger()?;
                let stamp = patch::stamp(&author, STRANGER);
                let mut signed = patch::add(repo, &author, STRANGER, &stamp, TITLE)?;
                let mut old = String::new();
                change_signed(&mut signed, |patch: &mut Patch| {
                    old = std::mem::replace(&mut patch.title, "Changed".to_owned());
                })
                .ok_or("can't read the patch")?;
                let id = add_patch(repo, signed)?;
                let description = format!(
                    "a changed patch: the title of {id} is Changed instead of {old}, under the old signature"
                );
                (Part::Patch(id), description)
            }
            Self::RevealingPatch => {
                let signed = patch::add(repo, &stranger()?, STRANGER, REVEALING, TITLE)?;
                let id = add_patch(repo, signed)?;
                let description =
                    format!("a patch with a revealing commit: {id} is by {REVEALING}");
                (Part::Patch(id), description)
            }
            // Its signature and its commit are good, so other nodes store it.
            Self::ConfusingPatch => {
                let author = stranger()?;
                let (nickname, title) = (CONFUSING_NICKNAME, CONFUSING_TITLE);
                let stamp = patch::stamp(&author, nickname);
                let signed = patch::add(repo, &author, nickname, &stamp, title)?;
                let id = add_patch(repo, signed)?;
                let description = format!(
                    "a patch with control characters: {id} has the nickname {nickname:?} and the title {title:?}"
                );
                (Part::Patch(id), description)
            }
            // `Shared::take` does this, and says so.
            Self::KeptOffers => (Part::Nothing, String::new()),
        };
        Ok(Change {
            part,
            description,
            offers,
        })
    }
}

/// Makes the test peer list this patch.
fn add_patch(repo: &mut Repo, signed: Vec<u8>) -> Result<PatchId, String> {
    let (_, patch): (_, Patch) = split_signed(&signed).ok_or("can't read the patch")?;
    let id = patch.id();
    repo.patches.push((id, signed));
    Ok(id)
}

const STRANGER: &str = "stranger";

/// Someone who has nothing to do with the repo.
fn stranger() -> Result<Identity, String> {
    let nickname = Nickname::parse(STRANGER).map_err(|e| e.to_string())?;
    Identity::generate(nickname).map_err(|e| e.to_string())
}

/// Puts the default branch at a commit that doesn't exist, and says so.
fn move_default_branch(state: &mut State) -> String {
    let branch = &state.default_branch;
    let Some(hash) = state.refs.get_mut(branch) else {
        return format!("{branch} is missing");
    };
    let first = if hash.starts_with('0') { "1" } else { "0" };
    let new = format!("{first}{}", &hash[1..]);
    let old = std::mem::replace(hash, new);
    format!("{branch} is at {hash} instead of {old}")
}

/// Changes a signed record, but keeps its signature.
fn change_signed<T>(signed: &mut Vec<u8>, change: impl FnOnce(&mut T)) -> Option<()>
where
    T: Serialize + serde::de::DeserializeOwned,
{
    let (signature, mut record) = split_signed(signed)?;
    change(&mut record);
    *signed = [&signature[..], &encode(&record)].concat();
    Some(())
}

fn encode(value: &impl Serialize) -> Vec<u8> {
    postcard::to_allocvec(value).expect("every record can be encoded")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gittorrent_core::chunks::Manifest;
    use gittorrent_core::records::{BadRecord, Records, RepoId};

    use super::*;
    use crate::Pack;

    /// A genuine repo with two chunks.
    fn new_repo() -> (RepoId, Repo) {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let content = vec![7; CHUNK_SIZE + 3];
        let manifest = Manifest::of(&content[..]).unwrap();
        let id = manifest.id();
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "0".repeat(40))]),
            packs: vec![id],
        };
        let repo = Repo {
            records: Records::new(&genesis, &state, &alice),
            packs: vec![Pack {
                id,
                manifest,
                content,
            }],
            peers: Vec::new(),
            patches: Vec::new(),
        };
        (genesis.id(), repo)
    }

    #[test]
    fn each_changed_record_is_the_only_wrong_one() {
        for (misbehaviour, wrong) in [
            (Misbehaviour::ChangedGenesis, BadRecord::Genesis),
            (Misbehaviour::ChangedMembership, BadRecord::Membership),
            (Misbehaviour::ChangedState, BadRecord::State),
            (Misbehaviour::ForgedState, BadRecord::State),
        ] {
            let (id, mut repo) = new_repo();
            let good = repo.records.clone();
            assert!(good.verify(id).is_ok());
            let change = misbehaviour.apply(&mut repo).unwrap();
            assert_eq!(change.part, Part::Records);
            let bad = repo.records;
            assert_eq!(bad.verify(id), Err(wrong));

            let differs = [
                (good.genesis, bad.genesis),
                (good.membership, bad.membership),
                (good.state, bad.state),
            ];
            assert_eq!(differs.iter().filter(|(good, bad)| good != bad).count(), 1);
        }
    }

    #[test]
    fn a_forged_state_is_newer_and_really_signed() {
        let (_, mut repo) = new_repo();
        let change = Misbehaviour::ForgedState.apply(&mut repo).unwrap();
        let (_, state): (_, State) = split_signed(&repo.records.state).unwrap();
        assert_eq!(state.number, 2);
        assert_eq!(
            state.refs["refs/heads/main"],
            format!("1{}", "0".repeat(39))
        );
        // Whoever signed it would have to be a maintainer.
        let (_, signer) = change.description.split_once("signed by ").unwrap();
        let signer = signer.split(',').next().unwrap();
        let genesis: Genesis = decode(&repo.records.genesis).unwrap();
        assert_ne!(signer, genesis.founder.to_string());
    }

    /// A genuine repo with a real git commit in it.
    fn new_git_repo(format: &str) -> (RepoId, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(&dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet", "--object-format", format]);
        git(&["commit", "--quiet", "--allow-empty", "--message=first"]);
        let head = git(&["rev-parse", "HEAD"]);
        let name = git(&["pack-objects", "--quiet", "--all", "test"]);
        let content = std::fs::read(dir.path().join(format!("test-{name}.pack"))).unwrap();

        let (id, mut repo) = new_repo();
        let (_, mut state): (_, State) = split_signed(&repo.records.state).unwrap();
        let manifest = Manifest::of(&content[..]).unwrap();
        state.packs = vec![manifest.id()];
        state.refs = BTreeMap::from([("refs/heads/main".to_owned(), head)]);
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        repo.records.state = state.sign(&alice);
        repo.packs = vec![Pack {
            id: manifest.id(),
            manifest,
            content,
        }];
        (id, repo)
    }

    #[test]
    fn a_changed_patch_differs_from_what_was_signed_only_in_its_title() {
        for format in ["sha1", "sha256"] {
            let (id, mut repo) = new_git_repo(format);
            let records = repo.records.clone();
            let change = Misbehaviour::ChangedPatch.apply(&mut repo).unwrap();
            let (patch_id, signed) = repo.patches[0].clone();
            assert_eq!(change.part, Part::Patch(patch_id));
            assert_eq!(Patch::verify(&signed, id), None);
            let (signature, mut patch): (_, Patch) = split_signed(&signed).unwrap();
            assert_eq!(patch.id(), patch_id);
            assert_eq!(patch.title, "Changed");
            patch.title = "Improve it".to_owned();
            let original = [&signature[..], &postcard::to_allocvec(&patch).unwrap()].concat();
            assert_eq!(Patch::verify(&original, id), Some(patch.clone()));

            // Everything official is genuine, and its pack is there too.
            assert_eq!(repo.records, records);
            assert_eq!(repo.packs.len(), 2);
            assert_eq!(repo.packs[1].id, patch.pack);
        }
    }

    #[test]
    fn a_revealing_patch_is_really_signed() {
        let (id, mut repo) = new_git_repo("sha1");
        let change = Misbehaviour::RevealingPatch.apply(&mut repo).unwrap();
        let (patch_id, signed) = repo.patches[0].clone();
        assert_eq!(change.part, Part::Patch(patch_id));
        let patch = Patch::verify(&signed, id).unwrap();
        assert_eq!(patch.id(), patch_id);
        assert_eq!(patch.nickname, "stranger");
        assert!(change.description.contains(REVEALING));
    }

    #[test]
    fn a_confusing_patch_is_valid_and_described_as_plain_text() {
        let (id, mut repo) = new_git_repo("sha1");
        let change = Misbehaviour::ConfusingPatch.apply(&mut repo).unwrap();
        let (patch_id, signed) = repo.patches[0].clone();
        assert_eq!(change.part, Part::Patch(patch_id));
        let patch = Patch::verify(&signed, id).unwrap();
        assert_eq!(patch.nickname, CONFUSING_NICKNAME);
        assert_eq!(patch.title, CONFUSING_TITLE);
        assert!(Nickname::parse(&patch.nickname).is_err());
        let is_harmless = |c: char| c == ' ' || c.is_ascii_graphic();
        let description = change.description;
        assert!(description.chars().all(is_harmless), "{description:?}");
    }

    #[test]
    fn a_changed_manifest_can_still_be_read() {
        let (_, mut repo) = new_repo();
        let change = Misbehaviour::ChangedManifest.apply(&mut repo).unwrap();
        let pack = &repo.packs[0];
        assert_eq!(change.part, Part::Manifest(pack.id));
        assert_ne!(pack.manifest.id(), pack.id);
        assert_eq!(pack.manifest.len(), 2);
        assert!(pack.manifest.matches(0, &pack.content[..CHUNK_SIZE]));
        assert!(!pack.manifest.matches(1, &pack.content[CHUNK_SIZE..]));
    }

    #[test]
    fn only_the_last_chunk_is_changed() {
        let (_, mut repo) = new_repo();
        let change = Misbehaviour::ChangedChunk.apply(&mut repo).unwrap();
        let pack = &repo.packs[0];
        assert_eq!(change.part, Part::Chunk(pack.id, 1));
        assert!(change.description.contains("chunk 2 of 2 is 0x06"));
        assert!(pack.manifest.matches(0, &pack.content[..CHUNK_SIZE]));
        assert!(!pack.manifest.matches(1, &pack.content[CHUNK_SIZE..]));
    }

    #[test]
    fn every_chunk_is_corrupted_but_the_rest_is_genuine() {
        let (id, mut repo) = new_repo();
        let change = Misbehaviour::CorruptedChunks.apply(&mut repo).unwrap();
        let pack = &repo.packs[0];
        assert!(repo.records.verify(id).is_ok());
        assert_eq!(pack.manifest.id(), pack.id);
        for (index, chunk) in pack.content.chunks(CHUNK_SIZE).enumerate() {
            assert!(!pack.manifest.matches(index, chunk), "{index}");
            assert!(change.affects(&Part::Chunk(pack.id, index)));
        }
        assert!(!change.affects(&Part::Manifest(pack.id)));
        assert_eq!(change.offers, None);
    }

    #[test]
    fn what_is_oversized_is_only_offered() {
        for (misbehaviour, limit) in [
            (Misbehaviour::OversizedManifest, 16 * 1024 * 1024),
            (Misbehaviour::OversizedChunk, CHUNK_SIZE as u32),
        ] {
            let (id, mut repo) = new_repo();
            let change = misbehaviour.apply(&mut repo).unwrap();
            assert!(change.offers.unwrap() > limit);
            // The repo itself stays as it was.
            let pack = &repo.packs[0];
            assert!(repo.records.verify(id).is_ok());
            assert_eq!(Manifest::of(&pack.content[..]).unwrap().id(), pack.id);
            let is_manifest = misbehaviour == Misbehaviour::OversizedManifest;
            assert_eq!(change.affects(&Part::Manifest(pack.id)), is_manifest);
            assert_eq!(change.affects(&Part::Chunk(pack.id, 1)), !is_manifest);
            assert!(!change.affects(&Part::Records));
        }
    }

    #[test]
    fn an_ip_address_is_only_in_the_list_of_peers() {
        let (id, mut repo) = new_repo();
        let change = Misbehaviour::IpAddressPeer.apply(&mut repo).unwrap();
        assert_eq!(change.part, Part::Peers);
        assert!(change.description.contains(IP_ADDRESS));
        assert_eq!(repo.peers, [IP_ADDRESS]);
        assert!(repo.records.verify(id).is_ok());
    }

    #[test]
    fn an_old_state_is_genuine() {
        let (id, mut repo) = new_repo();
        let before = repo.records.clone();
        let change = Misbehaviour::OldState.apply(&mut repo).unwrap();
        assert_eq!(change.part, Part::Records);
        assert!(change.description.ends_with(": number 1"));
        assert_eq!(repo.records, before);
        assert!(repo.records.verify(id).is_ok());
    }

    #[test]
    fn the_list_names_each_kind_and_its_story() {
        let list = list();
        let kinds = Misbehaviour::value_variants();
        assert_eq!(list.lines().count(), 1 + kinds.len());
        for (line, kind) in list.lines().skip(1).zip(kinds) {
            assert!(line.starts_with(&kind.name()), "{line}");
            assert!(line.contains(" US-"), "{line}");
        }
    }
}
