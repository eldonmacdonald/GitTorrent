//! Writes messages, and the records in them, so that people can read them.

use std::fmt::Write;

use data_encoding::HEXLOWER;
use gittorrent_core::records::{Genesis, Membership, Patch, Records, State};
use gittorrent_net::protocol::{Answer, Offered, Request, VERSION};
use serde::de::DeserializeOwned;

/// What one side of a connection sends.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    Request,
    Answer,
}

pub struct Readable {
    /// Good for a file name.
    pub name: &'static str,
    /// Has several lines.
    pub text: String,
}

/// Shows every field of a message.
pub fn describe(message: &[u8], kind: Kind) -> Readable {
    let content = match message {
        [VERSION, _, _, _, _, content @ ..] => content,
        _ => &[],
    };
    let described = match kind {
        Kind::Request => decode(content).map(|request| describe_request(&request)),
        Kind::Answer => decode(content).map(|answer| describe_answer(&answer)),
    };
    let (name, text) = described.unwrap_or_else(|| {
        let text = "This isn't a complete message of a known kind.\n".to_owned();
        ("unreadable", text)
    });
    let version = match message {
        [version, ..] => format!("protocol version: {version}\n"),
        [] => String::new(),
    };
    let size = message.len();
    Readable {
        name,
        text: format!("{version}size: {size} bytes\n{text}"),
    }
}

fn describe_request(request: &Request) -> (&'static str, String) {
    match request {
        Request::Records(repo) => ("request-for-records", format!("repo: {repo}\n")),
        Request::Manifest(pack) => ("request-for-manifest", format!("pack: {pack}\n")),
        Request::Chunk(pack, index) => {
            let number = u64::from(*index) + 1;
            let text = format!("pack: {pack}\nchunk: {number}\n");
            ("request-for-chunk", text)
        }
        Request::Peers(repo) => ("request-for-peers", format!("repo: {repo}\n")),
        Request::Announce(repo, peer) => {
            let text = format!("repo: {repo}\n{}", describe_peer(peer));
            ("announcement", text)
        }
        Request::Offer(repo, offered) => {
            let offered = match offered {
                Offered::State(number) => format!("number: {number}"),
                Offered::Patch(patch) => format!("patch: {patch}"),
            };
            ("offer", format!("repo: {repo}\n{offered}\n"))
        }
        Request::Patches(repo) => ("request-for-patches", format!("repo: {repo}\n")),
        Request::Patch(patch) => ("request-for-patch", format!("patch: {patch}\n")),
    }
}

fn describe_answer(answer: &Answer) -> (&'static str, String) {
    match answer {
        Answer::Records(records) => ("records", describe_records(records)),
        Answer::UnknownRepo => ("unknown-repo", String::new()),
        Answer::Manifest(manifest) => ("manifest", describe_manifest(manifest)),
        Answer::Chunk(chunk) => {
            let hash = blake3::hash(chunk);
            let text = format!(
                "chunk size: {} bytes\nchunk hash: {hash}\nThe chunk is part of a file with compressed git objects.\n",
                chunk.len()
            );
            ("chunk", text)
        }
        Answer::UnknownPack => ("unknown-pack", String::new()),
        Answer::Peers(peers) if peers.is_empty() => {
            ("peers", "It names no other peers.\n".to_owned())
        }
        Answer::Peers(peers) => {
            let peers = peers.iter().map(|peer| describe_peer(peer));
            ("peers", peers.collect())
        }
        Answer::Noted => ("noted", String::new()),
        Answer::Accepted => ("accepted", String::new()),
        Answer::Declined => ("declined", String::new()),
        Answer::Patches(patches) if patches.is_empty() => {
            ("patches", "It has no patches.\n".to_owned())
        }
        Answer::Patches(patches) => {
            let patches = patches.iter().map(|patch| format!("patch: {patch}\n"));
            ("patches", patches.collect())
        }
        Answer::Patch(signed) => ("patch", describe_patch(signed)),
        Answer::UnknownPatch => ("unknown-patch", String::new()),
    }
}

/// Anything could be sent as an address, even what changes the terminal display.
fn describe_peer(peer: &str) -> String {
    format!("peer: {}\n", peer.escape_debug())
}

fn describe_records(records: &Records) -> String {
    let mut text = String::new();
    let genesis = decode(&records.genesis).map(|genesis: Genesis| {
        let random = HEXLOWER.encode(&genesis.random);
        format!(
            "    founder: {}\n    random value: {random}\n",
            genesis.founder
        )
    });
    let membership = split_signed(&records.membership).map(|(signature, membership)| {
        let Membership { repo, maintainers } = membership;
        let mut text = describe_signature(&signature);
        let _ = writeln!(text, "    repo: {repo}");
        for maintainer in maintainers {
            let _ = writeln!(text, "    maintainer: {maintainer}");
        }
        text
    });
    let state = split_signed(&records.state).map(|(signature, state)| {
        let State {
            repo,
            number,
            default_branch,
            refs,
            packs,
        } = state;
        let mut text = describe_signature(&signature);
        let _ = writeln!(text, "    repo: {repo}");
        let _ = writeln!(text, "    number: {number}");
        // Names could contain characters that change the terminal display.
        let _ = writeln!(
            text,
            "    default branch: {}",
            default_branch.escape_debug()
        );
        for (name, hash) in refs {
            let (name, hash) = (name.escape_debug(), hash.escape_debug());
            let _ = writeln!(text, "    {name}: {hash}");
        }
        for pack in packs {
            let _ = writeln!(text, "    pack: {pack}");
        }
        text
    });
    for (name, bytes, record) in [
        ("genesis record", &records.genesis, genesis),
        ("membership record", &records.membership, membership),
        ("state", &records.state, state),
    ] {
        let record =
            record.unwrap_or_else(|| format!("    unreadable: {}\n", HEXLOWER.encode(bytes)));
        let _ = write!(text, "{name}:\n{record}");
    }
    text
}

fn describe_patch(signed: &[u8]) -> String {
    let Some((signature, patch)) = split_signed::<Patch>(signed) else {
        return format!("unreadable: {}\n", HEXLOWER.encode(signed));
    };
    let id = patch.id();
    let Patch {
        repo,
        author,
        random,
        revision,
        nickname,
        title,
        day,
        base,
        head,
        pack,
    } = patch;
    let mut text = format!("patch: {id}\n{}", describe_signature(&signature));
    let _ = writeln!(text, "    repo: {repo}");
    let _ = writeln!(text, "    author: {author}");
    let _ = writeln!(text, "    random value: {}", HEXLOWER.encode(&random));
    let _ = writeln!(text, "    revision: {revision}");
    // These could contain characters that change the terminal display.
    let _ = writeln!(text, "    nickname: {}", nickname.escape_debug());
    let _ = writeln!(text, "    title: {}", title.escape_debug());
    let _ = writeln!(text, "    days since 1970: {day}");
    for base in base {
        let _ = writeln!(text, "    base: {}", base.escape_debug());
    }
    let _ = writeln!(text, "    head: {}", head.escape_debug());
    let _ = writeln!(text, "    pack: {pack}");
    text
}

fn describe_signature(signature: &[u8; 64]) -> String {
    format!("    signature: {}\n", HEXLOWER.encode(signature))
}

fn describe_manifest(manifest: &[u8]) -> String {
    let id = blake3::hash(manifest);
    let mut text = format!("pack: {id}\n");
    match decode::<Vec<[u8; 32]>>(manifest) {
        Some(hashes) => {
            for (index, hash) in hashes.iter().enumerate() {
                let hash = HEXLOWER.encode(hash);
                let _ = writeln!(text, "hash of chunk {}: {hash}", index + 1);
            }
        }
        None => {
            let _ = writeln!(text, "unreadable: {}", HEXLOWER.encode(manifest));
        }
    }
    text
}

/// Splits a signed record into the signature and the record, without checking
/// whether they fit together.
pub fn split_signed<T: DeserializeOwned>(signed: &[u8]) -> Option<([u8; 64], T)> {
    let (signature, record) = signed.split_first_chunk()?;
    Some((*signature, decode(record)?))
}

/// Refuses extra bytes at the end, so that they can't go unnoticed.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    match postcard::take_from_bytes(bytes) {
        Ok((value, [])) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gittorrent_core::chunks::Manifest;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::{PatchId, RepoId};
    use serde::Serialize;

    use super::*;

    fn message(content: &impl Serialize) -> Vec<u8> {
        let content = postcard::to_allocvec(content).unwrap();
        let length = u32::try_from(content.len()).unwrap();
        [&[VERSION][..], &length.to_be_bytes(), &content].concat()
    }

    #[test]
    fn shows_every_field_of_the_records() {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let (hash, pack) = ("c".repeat(40), Manifest::of(&b"x"[..]).unwrap().id());
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), hash.clone())]),
            packs: vec![pack],
        };
        let mut records = Records::new(&genesis, &state, &alice);
        let readable = describe(&message(&Answer::Records(records.clone())), Kind::Answer);
        assert_eq!(readable.name, "records");
        let (id, key) = (genesis.id(), alice.public_key().to_string());
        for line in [
            format!("protocol version: {VERSION}\n"),
            format!("founder: {key}\n"),
            format!("random value: {}\n", HEXLOWER.encode(&genesis.random)),
            format!(
                "signature: {}\n",
                HEXLOWER.encode(&records.membership[..64])
            ),
            format!("maintainer: {key}\n"),
            format!("signature: {}\n", HEXLOWER.encode(&records.state[..64])),
            format!("repo: {id}\n"),
            "number: 1\n".to_owned(),
            "default branch: refs/heads/main\n".to_owned(),
            format!("refs/heads/main: {hash}\n"),
            format!("pack: {pack}\n"),
        ] {
            assert!(readable.text.contains(&line), "{line}{}", readable.text);
        }

        // Shown in full if they make no sense, or have something extra.
        records.state.extend(b"secret");
        let bytes = HEXLOWER.encode(&records.state);
        let readable = describe(&message(&Answer::Records(records)), Kind::Answer);
        let line = format!("state:\n    unreadable: {bytes}\n");
        assert!(readable.text.contains(&line), "{}", readable.text);
    }

    #[test]
    fn control_characters_in_names_dont_reach_the_terminal() {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let genesis = Genesis::generate(alice.public_key()).unwrap();
        let bad = "\u{1b}[2J".to_owned();
        let state = State {
            repo: genesis.id(),
            number: 1,
            default_branch: bad.clone(),
            refs: BTreeMap::from([(bad.clone(), bad)]),
            packs: Vec::new(),
        };
        let records = Records::new(&genesis, &state, &alice);
        let readable = describe(&message(&Answer::Records(records)), Kind::Answer);
        assert!(!readable.text.contains('\u{1b}'));
        assert_eq!(readable.text.matches("\\u{1b}[2J").count(), 3);
    }

    #[test]
    fn shows_every_field_of_other_messages() {
        let manifest = Manifest::of(&b"x"[..]).unwrap();
        let (pack, hash) = (manifest.id(), blake3::hash(b"x"));
        let repo = RepoId::parse(&"ab".repeat(32)).unwrap();
        let patch = PatchId::parse(&"cd".repeat(32)).unwrap();
        let request = |request| describe(&message(&request), Kind::Request);
        let answer = |answer| describe(&message(&answer), Kind::Answer);
        for (readable, name, line) in [
            (
                request(Request::Chunk(pack, 0)),
                "request-for-chunk",
                format!("pack: {pack}\nchunk: 1\n"),
            ),
            (
                request(Request::Manifest(pack)),
                "request-for-manifest",
                format!("pack: {pack}\n"),
            ),
            (
                answer(Answer::Manifest(manifest.encode())),
                "manifest",
                format!("pack: {pack}\nhash of chunk 1: {hash}\n"),
            ),
            (
                answer(Answer::Chunk(b"x".to_vec())),
                "chunk",
                format!("chunk size: 1 bytes\nchunk hash: {hash}\n"),
            ),
            (
                request(Request::Peers(repo)),
                "request-for-peers",
                format!("repo: {repo}\n"),
            ),
            (
                request(Request::Announce(repo, "a.onion".to_owned())),
                "announcement",
                format!("repo: {repo}\npeer: a.onion\n"),
            ),
            (
                request(Request::Offer(repo, Offered::State(7))),
                "offer",
                format!("repo: {repo}\nnumber: 7\n"),
            ),
            (
                request(Request::Offer(repo, Offered::Patch(patch))),
                "offer",
                format!("repo: {repo}\npatch: {patch}\n"),
            ),
            (
                request(Request::Patches(repo)),
                "request-for-patches",
                format!("repo: {repo}\n"),
            ),
            (
                request(Request::Patch(patch)),
                "request-for-patch",
                format!("patch: {patch}\n"),
            ),
            (
                answer(Answer::Patches(vec![patch, patch])),
                "patches",
                format!("patch: {patch}\npatch: {patch}\n"),
            ),
            (
                answer(Answer::Patches(Vec::new())),
                "patches",
                "It has no patches.\n".to_owned(),
            ),
            (answer(Answer::UnknownPatch), "unknown-patch", String::new()),
            (
                answer(Answer::Peers(vec!["a".to_owned(), "\u{1b}".to_owned()])),
                "peers",
                "peer: a\npeer: \\u{1b}\n".to_owned(),
            ),
        ] {
            assert_eq!(readable.name, name);
            assert!(readable.text.contains(&line), "{}", readable.text);
        }
    }

    #[test]
    fn shows_every_field_of_a_patch() {
        let bob = Identity::generate(Nickname::parse("bob").unwrap()).unwrap();
        let patch = Patch {
            repo: RepoId::parse(&"ab".repeat(32)).unwrap(),
            author: bob.public_key(),
            random: [7; 32],
            revision: 2,
            nickname: "bob\u{1b}[2J".to_owned(),
            title: "Title\u{1b}[2J".to_owned(),
            day: 20_454,
            base: vec!["a".repeat(40), "b".repeat(40)],
            head: "c".repeat(40),
            pack: Manifest::of(&b"x"[..]).unwrap().id(),
        };
        let signed = patch.sign(&bob);
        let readable = describe(&message(&Answer::Patch(signed.clone())), Kind::Answer);
        assert_eq!(readable.name, "patch");
        for line in [
            format!("patch: {}\n", patch.id()),
            format!("signature: {}\n", HEXLOWER.encode(&signed[..64])),
            format!("repo: {}\n", patch.repo),
            format!("author: {}\n", patch.author),
            format!("random value: {}\n", "07".repeat(32)),
            "revision: 2\n".to_owned(),
            "nickname: bob\\u{1b}[2J\n".to_owned(),
            "title: Title\\u{1b}[2J\n".to_owned(),
            "days since 1970: 20454\n".to_owned(),
            format!("base: {}\n", "a".repeat(40)),
            format!("base: {}\n", "b".repeat(40)),
            format!("head: {}\n", "c".repeat(40)),
            format!("pack: {}\n", patch.pack),
        ] {
            assert!(readable.text.contains(&line), "{line}{}", readable.text);
        }

        let readable = describe(&message(&Answer::Patch(b"x".to_vec())), Kind::Answer);
        assert!(readable.text.contains("unreadable: 78\n"));
    }

    #[test]
    fn says_what_it_cant_read() {
        let mut extra = message(&Answer::UnknownPack);
        extra.push(0);
        for bad in [&[][..], &[VERSION], &[VERSION + 1, 0, 0, 0, 1, 1], &extra] {
            assert_eq!(describe(bad, Kind::Answer).name, "unreadable", "{bad:?}");
        }
        let other = describe(&[VERSION + 1], Kind::Request);
        let version = format!("protocol version: {}\n", VERSION + 1);
        assert!(other.text.starts_with(&version), "{}", other.text);
    }
}
