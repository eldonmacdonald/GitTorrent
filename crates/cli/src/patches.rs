//! Gets the patches that others submitted, and checks them before this node stores them and
//! passes them on. Whoever sends one can't be trusted: neither the signature nor the author
//! proves that it is harmless.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Seek};
use std::sync::{Arc, Mutex};

use futures::future::join_all;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Patch, PatchId, RepoId};
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::count::read_commits_and_tags;
use gittorrent_gitio::pack::Object;
use gittorrent_gitio::sanitize::{Detail, find_details};
use gittorrent_gitio::settings::Author;
use gittorrent_net::monitor::Purpose;
use gittorrent_net::protocol::{self, Error};
use gittorrent_net::swarm;
use gittorrent_net::transport::Transport;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, OnceCell};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::commits::{describe_object, list_published, message_title};
use crate::daemon::without_self;
use crate::links::printable;
use crate::sync::{FromOffer, MAX_ASKED, Syncer};

/// How many characters of a commit's title a patch has.
const MAX_TITLE: usize = 200;

/// Why a patch wasn't stored.
enum Problem {
    /// The peer went offline, or doesn't have the patch any more.
    Lost,
    /// The peer sent something that no honest one does.
    Bad(String),
    /// Something is wrong on this computer.
    Own(String),
}

impl From<Error> for Problem {
    fn from(error: Error) -> Self {
        match error {
            Error::Connection(_) | Error::UnknownPatch | Error::UnknownPack => Self::Lost,
            error => Self::Bad(error.to_string()),
        }
    }
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Self::Own(format!("couldn't store a patch: {error}"))
    }
}

/// What several peers that are asked at the same time have in common.
#[derive(Default)]
struct Round {
    /// The official commits, which take a while to list in a large repo.
    published: OnceCell<Published>,
    /// Whoever has the lock of a patch is getting it.
    turns: Mutex<HashMap<PatchId, Arc<tokio::sync::Mutex<()>>>>,
}

struct Published {
    hashes: HashSet<String>,
    is_sha256: bool,
}

impl<T: Transport> Syncer<T> {
    /// Asks the peers in the URL and some other known ones for patches that this node
    /// doesn't have yet, and stores those that are good. Tells `answered` once it has
    /// everything that one of them has.
    pub async fn get_patches(&self, url: &RepoUrl, answered: &Notify) {
        let mut peers = without_self(&self.store, url).peers;
        for peer in self.contacts.next(url.repo, MAX_ASKED) {
            if !peers.contains(&peer) {
                peers.push(peer);
            }
        }
        let round = Round::default();
        let ask = |peer| self.get_patches_from(url.repo, peer, &round, answered);
        join_all(peers.into_iter().map(ask)).await;
    }

    async fn get_patches_from(
        &self,
        repo: RepoId,
        peer: OnionAddress,
        round: &Round,
        answered: &Notify,
    ) {
        let transport = self.transport(repo, Purpose::GetPatches);
        let get = async {
            let found = swarm::find_patches(&transport, peer, repo, self.waits).await;
            let (mut stream, patches) = found.ok_or(Problem::Lost)??;
            for patch in patches {
                let turn = round
                    .turns
                    .lock()
                    .unwrap()
                    .entry(patch)
                    .or_default()
                    .clone();
                // Another peer may be sending the same one. If that takes long, this one can
                // still be faster.
                let _turn = timeout(self.waits.slow, turn.lock()).await;
                self.get_patch(&mut stream, repo, patch, round).await?;
            }
            Ok(())
        };
        match get.await {
            Ok(()) => {
                self.contacts.answered(repo, peer);
                answered.notify_one();
            }
            Err(Problem::Lost) => {}
            Err(Problem::Bad(reason)) => {
                self.monitor.report(repo, Some(peer), &reason);
                self.contacts.remove(repo, peer);
            }
            Err(Problem::Own(reason)) => self.monitor.report(repo, None, &reason),
        }
    }

    /// Takes a patch from a peer that offered it over this connection, unless this node has
    /// it already. Nobody learns who the peer is.
    pub async fn take_patch<S>(&self, stream: &mut S, repo: RepoId, patch: PatchId)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let permit = self.taking.try_acquire();
        let accept = permit.is_ok() && matches!(self.store.patch(repo, patch), Ok(None));
        if protocol::answer_offer(stream, accept).await.is_err() || !accept {
            return;
        }
        match self.get_patch(stream, repo, patch, &Round::default()).await {
            // Someone who goes offline did nothing wrong, and can offer it again.
            Ok(()) | Err(Problem::Lost) => {}
            Err(Problem::Bad(reason)) => {
                let reason = format!("refused a patch that a peer offered: {reason}");
                self.monitor.report(repo, None, &reason);
            }
            Err(Problem::Own(reason)) => self.monitor.report(repo, None, &reason),
        }
    }

    /// Gets a patch over this connection, checks it and stores it. If it builds on official
    /// commits that this node doesn't have yet, this leaves it for later.
    async fn get_patch<S>(
        &self,
        stream: &mut S,
        repo: RepoId,
        id: PatchId,
        round: &Round,
    ) -> Result<(), Problem>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        if self.store.patch(repo, id)?.is_some() {
            return Ok(());
        }
        let request = protocol::request_patch(stream, repo, id);
        let (signed, patch) = swarm::in_time(self.waits, request).await?;
        let list = || self.list_published(repo);
        let published = round.published.get_or_try_init(list).await?;
        if (patch.head.len() == 64) != published.is_sha256 {
            let reason = "it sent a patch with another kind of hashes than the repo has";
            return Err(Problem::Bad(reason.to_owned()));
        }
        let is_known = |base: &String| published.hashes.contains(base);
        if !patch.base.iter().all(is_known) {
            return Ok(());
        }

        let mut packs = FromOffer {
            stream,
            waits: self.waits,
            error: None,
        };
        let copies = self.collect(&[patch.pack], &mut packs).await;
        let mut copies = copies.map_err(|reason| match packs.error {
            Some(error) => error.into(),
            None => Problem::Own(reason),
        })?;
        let mut pack = copies.packs.pop().ok_or(Problem::Lost)?;
        let hashes = published.hashes.clone();
        let store = self.store.clone();
        let save = move || {
            check(&pack.1, &patch, &hashes)?;
            store.add_patch(repo, &signed, &mut pack)?;
            Ok(())
        };
        // This shouldn't keep other nodes waiting.
        let saved = spawn_blocking(save).await;
        saved.unwrap_or_else(|error| Err(Problem::Own(error.to_string())))
    }

    /// Lists every commit and tag that was ever official, as far as this node knows.
    async fn list_published(&self, repo: RepoId) -> Result<Published, Problem> {
        let store = self.store.clone();
        let list = move || {
            // The repo can have been removed since.
            let state = store.state(repo)?.ok_or(Problem::Lost)?;
            let is_sha256 = state.refs.values().any(|hash| hash.len() == 64);
            let (hashes, _) = list_published(&store, &state, is_sha256)?;
            Ok(Published { hashes, is_sha256 })
        };
        let listed = spawn_blocking(list).await;
        listed.unwrap_or_else(|error| Err(Problem::Own(error.to_string())))
    }
}

/// Fails unless a pack has every new commit of this patch, and none of them shows more than
/// the author's GitTorrent name. That is the same rule as for a push, but whoever sent this
/// can use a program that skips it. Files and folders aren't checked, because that would
/// need the whole repo.
fn check(pack: &File, patch: &Patch, published: &HashSet<String>) -> Result<(), Problem> {
    let bad = |reason: String| Problem::Bad(format!("it sent a patch that {reason}"));
    let mut pack = pack.try_clone()?;
    pack.rewind()?;
    let new = read_commits_and_tags(pack, patch.head.len() == 64);
    let new = new.map_err(|error| bad(format!("can't be read: {error}")))?;
    let author = Author {
        name: patch.nickname.clone(),
        email: patch.author.email(),
    };
    for object in &new {
        if published.contains(&object.hash) {
            continue;
        }
        let details = find_details(&object.content, &author);
        if !details.is_empty() {
            let details: Vec<_> = details.iter().map(kind).collect();
            return Err(bad(format!(
                "shows more than its author's GitTorrent name: the {} has {}",
                describe_object(object),
                details.join(", ")
            )));
        }
    }

    let new: HashMap<_, _> = new
        .iter()
        .map(|object| (&object.hash[..], object))
        .collect();
    if let Some(head) = new.get(&patch.head[..])
        && patch_title(head) != patch.title
    {
        return Err(bad("has another title than its newest commit".to_owned()));
    }
    // Whatever is missing from the pack couldn't be checked.
    let mut seen = HashSet::new();
    let mut next = vec![&patch.head[..]];
    while let Some(hash) = next.pop() {
        if published.contains(hash) || !seen.insert(hash) {
            continue;
        }
        let Some(commit) = new.get(hash).filter(|object| !object.is_tag) else {
            // It can be anything, because a commit that was made up names it.
            let hash: String = hash.chars().take(12).collect();
            return Err(bad(format!("lacks the commit {}", printable(&hash))));
        };
        next.extend(commit.links());
    }
    Ok(())
}

/// Names what a commit shows, but doesn't repeat it, because it can be long and is about
/// someone else.
fn kind(detail: &Detail) -> &'static str {
    match detail {
        Detail::Person(_) => "another name or email",
        Detail::Time => "an exact time",
        Detail::Timezone(_) => "a timezone",
        Detail::UnknownDate => "a date in an unknown format",
        Detail::Signature => "a signature",
        Detail::MergedTag => "a signed tag that was merged",
    }
}

/// The title of a patch, given its newest commit.
pub(crate) fn patch_title(head: &Object) -> String {
    message_title(head, MAX_TITLE).0
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use gittorrent_core::chunks::Manifest;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;
    use gittorrent_gitio::repo::Repo;
    use tempfile::TempDir;

    use super::*;

    /// A git repo in which bob makes a patch on top of `base`.
    struct Work {
        dir: TempDir,
        bob: Identity,
        base: String,
    }

    impl Work {
        fn new(format: &str) -> Self {
            let mut work = Self {
                dir: tempfile::tempdir().unwrap(),
                bob: Identity::generate(Nickname::parse("bob").unwrap()).unwrap(),
                base: String::new(),
            };
            work.git(&["init", "--quiet", "--object-format", format], "");
            // Whatever is official stays as it is.
            work.base = work.commit(&[], "Real Name <real@example.com> 1700000001 +0530", "base");
            work
        }

        fn git(&self, args: &[&str], input: &str) -> String {
            let mut git = Command::new("git")
                .args(args)
                .current_dir(&self.dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = git.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
            drop(stdin);
            let output = git.wait_with_output().unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        fn stamp(&self) -> String {
            format!("bob <{}> 1767225600 +0000", self.bob.public_key().email())
        }

        /// Makes a commit without any checks, and returns its hash.
        fn commit(&self, parents: &[&str], stamp: &str, message: &str) -> String {
            let tree = self.git(&["mktree"], "");
            let parents: String = parents.iter().map(|p| format!("parent {p}\n")).collect();
            let commit =
                format!("tree {tree}\n{parents}author {stamp}\ncommitter {stamp}\n\n{message}\n");
            let args = [
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                "--stdin",
            ];
            self.git(&args, &commit)
        }

        /// A clean commit of bob's.
        fn clean(&self, parents: &[&str], message: &str) -> String {
            self.commit(parents, &self.stamp(), message)
        }

        /// A pack with exactly these objects.
        fn pack(&self, objects: &[&str]) -> File {
            let name = self.git(&["pack-objects", "--quiet", "test"], &objects.join("\n"));
            File::open(self.dir.path().join(format!("test-{name}.pack"))).unwrap()
        }

        fn patch(&self, head: &str, title: &str, pack: &File) -> Patch {
            let genesis = Genesis::generate(self.bob.public_key()).unwrap();
            let mut pack = pack.try_clone().unwrap();
            let manifest = Manifest::of(&pack).unwrap();
            pack.rewind().unwrap();
            Patch {
                repo: genesis.id(),
                author: self.bob.public_key(),
                random: [1; 32],
                revision: 1,
                nickname: "bob".to_owned(),
                title: title.to_owned(),
                day: 20_454,
                base: vec![self.base.clone()],
                head: head.to_owned(),
                pack: manifest.id(),
            }
        }

        /// Checks a patch with these objects. Returns why it is refused.
        fn check(&self, head: &str, title: &str, objects: &[&str]) -> Result<(), String> {
            let pack = self.pack(objects);
            self.check_pack(&pack, &self.patch(head, title, &pack))
        }

        fn check_pack(&self, pack: &File, patch: &Patch) -> Result<(), String> {
            let published = HashSet::from([self.base.clone()]);
            check(pack, patch, &published).map_err(|problem| match problem {
                Problem::Bad(reason) => reason,
                Problem::Own(reason) => panic!("{reason}"),
                Problem::Lost => panic!(),
            })
        }
    }

    #[test]
    fn a_patch_is_good_if_all_of_it_is_there_and_reveals_nothing() {
        for format in ["sha1", "sha256"] {
            let work = Work::new(format);
            let first = work.clean(&[&work.base], "first");
            let side = work.clean(&[&work.base], "side");
            let head = work.clean(&[&first, &side], "The title\n\nMore of it");
            let all = [&first[..], &side, &head];
            assert_eq!(work.check(&head, "The title", &all), Ok(()), "{format}");
            // Official commits can be there again, whatever they show.
            let more = [&all[..], &[&work.base]].concat();
            assert_eq!(work.check(&head, "The title", &more), Ok(()), "{format}");
            // A history of its own is fine too.
            let alone = work.clean(&[], "alone");
            assert_eq!(work.check(&alone, "alone", &[&alone]), Ok(()), "{format}");
        }
    }

    #[test]
    fn a_patch_that_shows_more_than_the_authors_name_is_bad() {
        let work = Work::new("sha1");
        let email = work.bob.public_key().email();
        for (stamp, reason) in [
            (
                format!("Real <{email}> 1767225600 +0000"),
                "another name or email",
            ),
            (
                "bob <real@example.com> 1767225600 +0000".to_owned(),
                "another name or email",
            ),
            (format!("bob <{email}> 1767225601 +0000"), "an exact time"),
            (format!("bob <{email}> 1767225600 +0530"), "a timezone"),
        ] {
            let revealing = work.commit(&[&work.base], &stamp, "bad\u{1b}");
            let head = work.clean(&[&revealing], "good");
            // Its place in the history makes no difference.
            for (head, title, objects) in [
                (&revealing, "bad\u{1b}", vec![&revealing[..]]),
                (&head, "good", vec![&revealing, &head]),
            ] {
                let error = work.check(head, title, &objects).unwrap_err();
                let expected = format!(
                    "it sent a patch that shows more than its author's GitTorrent name: the commit {} (",
                    &revealing[..12]
                );
                assert!(error.starts_with(&expected), "{error}");
                assert!(error.contains(reason), "{error}");
                // This is only about whoever made it, and shown to someone else.
                assert!(
                    !error.contains("Real") && !error.contains("real@"),
                    "{error}"
                );
                assert!(!error.contains('\u{1b}'), "{error}");
            }
        }

        // It isn't by the author of the patch, even if it is by someone with an identity.
        let carol = Identity::generate(Nickname::parse("carol").unwrap()).unwrap();
        let stamp = format!("carol <{}> 1767225600 +0000", carol.public_key().email());
        let other = work.commit(&[&work.base], &stamp, "other");
        let error = work.check(&other, "other", &[&other]).unwrap_err();
        assert!(error.contains("another name or email"), "{error}");

        // Nor can it hide in a commit or tag that isn't a part of the patch.
        let head = work.clean(&[&work.base], "good");
        let error = work.check(&head, "good", &[&head, &other]).unwrap_err();
        assert!(error.contains("(other) has another name"), "{error}");
        let tag = format!(
            "object {head}\ntype commit\ntag v1\ntagger Real <real@example.com> 1 +0000\n\n"
        );
        let tag = work.git(&["hash-object", "-t", "tag", "-w", "--stdin"], &tag);
        let error = work.check(&head, "good", &[&head, &tag]).unwrap_err();
        assert!(error.contains("the tag v1 ("), "{error}");
    }

    #[test]
    fn a_patch_that_lacks_a_commit_is_bad() {
        let work = Work::new("sha1");
        let first = work.clean(&[&work.base], "first");
        let head = work.clean(&[&first], "second");
        let error = work.check(&head, "second", &[&head]).unwrap_err();
        let expected = format!("it sent a patch that lacks the commit {}", &first[..12]);
        assert_eq!(error, expected);
        let error = work.check(&head, "second", &[&first]).unwrap_err();
        assert!(error.contains("lacks the commit"), "{error}");

        // Someone can make up a commit whose parent has no hash at all.
        for parent in ["a", "\u{1b}é", "", "ééééééééééééé"] {
            let head = work.clean(&[parent], "odd");
            let error = work.check(&head, "odd", &[&head]).unwrap_err();
            assert!(error.contains("lacks the commit"), "{error}");
            assert!(!error.contains('\u{1b}'), "{error}");
        }

        // The newest one must be a commit.
        let tagger = work.stamp();
        let tag = format!("object {head}\ntype commit\ntag v1\ntagger {tagger}\n\nv1\n");
        let tag = work.git(&["hash-object", "-t", "tag", "-w", "--stdin"], &tag);
        let error = work.check(&tag, "v1", &[&first, &head, &tag]).unwrap_err();
        assert!(error.contains("lacks the commit"), "{error}");
    }

    #[test]
    fn a_patch_with_a_wrong_title_or_an_unreadable_pack_is_bad() {
        let work = Work::new("sha1");
        let head = work.clean(&[&work.base], "The title");
        let error = work.check(&head, "Another title", &[&head]).unwrap_err();
        assert!(error.contains("another title than its newest"), "{error}");

        let mut noise = tempfile::tempfile().unwrap();
        noise.write_all(b"not a pack").unwrap();
        noise.rewind().unwrap();
        let patch = work.patch(&head, "The title", &noise);
        let error = work.check_pack(&noise, &patch).unwrap_err();
        assert!(error.starts_with("it sent a patch that can't be read: "));
    }

    #[test]
    fn a_long_title_is_cut_the_same_way_everywhere() {
        let work = Work::new("sha1");
        let long = "é".repeat(300);
        let head = work.clean(&[&work.base], &long);
        let title = "é".repeat(MAX_TITLE);
        assert_eq!(work.check(&head, &title, &[&head]), Ok(()));
        assert!(work.check(&head, &long, &[&head]).is_err());
    }

    /// The submitting side uses the same rules, so honest patches always pass.
    #[test]
    fn a_pack_that_git_makes_for_a_push_can_be_checked() {
        let work = Work::new("sha1");
        let mut head = work.base.clone();
        for number in 0..30 {
            // So similar that git stores only their differences.
            let message = format!("{}\n\n{number}", "The same long title. ".repeat(20));
            head = work.clean(&[&head], &message);
        }
        let pack = tempfile::tempfile().unwrap();
        let repo = Repo::open(work.dir.path()).unwrap();
        repo.write_new_pack(&[&head], &[&work.base[..]], &pack)
            .unwrap();
        let mut start = pack.try_clone().unwrap();
        start.rewind().unwrap();
        let title: String = "The same long title. ".repeat(20);
        let title: String = title.trim_end().chars().take(MAX_TITLE).collect();
        let patch = work.patch(&head, &title, &pack);
        assert_eq!(work.check_pack(&pack, &patch), Ok(()));
    }

    #[test]
    fn the_whole_pack_is_read_wherever_the_file_was_left() {
        let work = Work::new("sha1");
        let head = work.clean(&[&work.base], "new");
        let mut pack = work.pack(&[&head]);
        let patch = work.patch(&head, "new", &pack);
        pack.seek(io::SeekFrom::End(0)).unwrap();
        assert_eq!(work.check_pack(&pack, &patch), Ok(()));
    }
}
