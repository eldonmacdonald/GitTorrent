//! Submits commits as a patch, which changes nothing that is official. Anyone with an
//! identity can do this.

use std::collections::HashSet;
use std::error::Error;
use std::io::Seek;
use std::path::Path;
use std::time::SystemTime;

use gittorrent_core::chunks::Manifest;
use gittorrent_core::files::describe;
use gittorrent_core::identity::LockedIdentity;
use gittorrent_core::records::{MAX_PATCH_RECORD, Patch, PatchId, Records};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::pack::Object;
use gittorrent_gitio::repo::Repo;
use gittorrent_net::protocol::MAX_MANIFEST;

use crate::patches::patch_title;
use crate::push::Update;
use crate::seed::{self, Copies};
use crate::sync::Times;
use crate::{commits, fetch, history, passphrase, warnings};

/// Where to push to for a new patch. Nothing ever has this name.
pub const NEW: &str = "refs/patches/new";

/// Whether a push asks for something that has to do with patches.
pub fn is_wanted(updates: &[Update]) -> bool {
    let is_patch = |update: &Update| update.name.starts_with("refs/patches/");
    updates.iter().any(is_patch)
}

/// A patch that waits on this node.
#[derive(Clone, Copy)]
pub struct Submitted {
    pub patch: PatchId,
    /// When to send it.
    pub due: SystemTime,
}

/// Stores a signed patch on this node, with the commits that aren't in the `official`
/// records of the repo at `url`. It is sent after a random time. With `dry_run`, this only
/// finds out whether that would work, and returns `None`. An error means that nothing was
/// submitted.
pub fn submit(
    data_dir: &Path,
    repo: &Repo,
    url: &RepoUrl,
    official: &Records,
    updates: &[Update],
    dry_run: bool,
) -> Result<Option<Submitted>, Box<dyn Error>> {
    let [update] = updates else {
        return Err("a patch has to be submitted by itself, so nothing was published. Push everything else separately".into());
    };
    let source = update.source.as_ref().filter(|_| update.name == NEW);
    let source = source.ok_or_else(|| {
        format!("only a new patch can be submitted, by pushing a commit to {NEW}")
    })?;
    if source.starts_with(history::KEPT) {
        return Err("this is the original history, which stays on this computer".into());
    }
    let identity = LockedIdentity::load(data_dir)?.ok_or(
        "a patch needs an identity, and there is none yet. To create one, run: gittorrent identity create",
    )?;
    let identity = identity.profile();
    let state = official.verify(url.repo)?;
    let (head, kind) = repo.find(source)?;
    if kind != "commit" {
        return Err(format!("a patch must be at a commit, and this is a {kind}").into());
    }

    // The user's repo may not have the newest official commits. Then those that it got last
    // tell where the patch starts.
    let last = fetch::load(repo, url.repo)?;
    let mut published = fetch::hashes(&state);
    published.extend(last.iter().flat_map(fetch::hashes));
    let new = repo.new_commits_and_tags(&[&head], &published)?;
    let newest = new.iter().find(|object| object.hash == head);
    let newest = newest.ok_or("there is nothing to submit, because all of this is official")?;
    let store = Store::new(data_dir);
    commits::check_new(&store, identity, &new, &state)?;
    warnings::confirm(repo, &store, identity, &new, &state, dry_run)?;
    if dry_run {
        return Ok(None);
    }

    // Preparing a large patch takes a while, so this comes first.
    passphrase::ensure_unlocked(data_dir)?;
    // It has no name, so nothing is left behind if this is stopped.
    let mut pack =
        tempfile::tempfile_in(data_dir).map_err(|e| describe(e, "can't write to", data_dir))?;
    repo.write_new_pack(&[&head], &published, &pack)?;
    pack.rewind()?;
    let manifest = Manifest::of(&pack)?;
    if manifest.encode().len() > MAX_MANIFEST {
        return Err("this patch is too large".into());
    }
    let mut random = [0; 32];
    getrandom::fill(&mut random)?;
    let patch = Patch {
        repo: url.repo,
        author: identity.key,
        random,
        revision: 1,
        nickname: identity.nickname.to_string(),
        title: patch_title(newest),
        day: today()?,
        base: repo.independent(&parents(&new))?,
        head,
        pack: manifest.id(),
    };
    let signed = passphrase::sign_patch(data_dir, &patch)?;
    if signed.len() > MAX_PATCH_RECORD {
        return Err("this patch builds on too many different branches".into());
    }
    if store.state(url.repo)?.is_none() {
        // Others can get the patch only from a node that shares the repo.
        seed::seed(data_dir, url, official, Copies::new(data_dir))?;
    }
    let due = SystemTime::now() + Times::current().after_submission();
    let patch = store.add_unsent_patch(url.repo, &signed, &mut (manifest, pack), due)?;
    Ok(Some(Submitted { patch, due }))
}

/// The commits on which these build.
fn parents(new: &[Object]) -> Vec<&str> {
    let known: HashSet<_> = new.iter().map(|object| &object.hash[..]).collect();
    let mut parents: Vec<_> = new.iter().flat_map(Object::links).collect();
    parents.retain(|parent| !known.contains(parent));
    parents.sort_unstable();
    parents.dedup();
    parents
}

/// In days since the start of 1970 in UTC. Anything more exact could tell when the user is
/// at the computer.
fn today() -> Result<u32, Box<dyn Error>> {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    Ok(u32::try_from(now.as_secs() / (24 * 60 * 60))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_push_is_about_patches_if_any_part_of_it_is() {
        let updates = |lines: &[&str]| -> Vec<Update> {
            lines
                .iter()
                .map(|line| Update::parse(line).unwrap())
                .collect()
        };
        for lines in [
            &["push HEAD:refs/patches/new"][..],
            &["push +HEAD:refs/patches/new"],
            &["push :refs/patches/new"],
            &["push HEAD:refs/patches/0123"],
            &["push main:refs/heads/main", "push main:refs/patches/new"],
        ] {
            assert!(is_wanted(&updates(lines)), "{lines:?}");
        }
        for lines in [
            &["push main:refs/heads/main"][..],
            &["push refs/patches/new:refs/heads/main"],
            &["push main:refs/heads/refs/patches/new"],
        ] {
            assert!(!is_wanted(&updates(lines)), "{lines:?}");
        }
    }

    #[test]
    fn a_patch_builds_on_every_parent_that_isnt_a_part_of_it() {
        let commit = |hash: &str, parents: &[&str]| {
            let parents: String = parents.iter().map(|p| format!("parent {p}\n")).collect();
            Object {
                hash: hash.to_owned(),
                is_tag: false,
                content: format!("tree 1\n{parents}\nparent no\n").into_bytes(),
            }
        };
        let new = [
            commit("d", &["c", "b"]),
            commit("c", &["b", "a"]),
            commit("e", &["d"]),
        ];
        assert_eq!(parents(&new), ["a", "b"]);
        assert_eq!(parents(&[commit("a", &[])]), Vec::<&str>::new());
    }

    #[test]
    fn only_the_day_of_a_patch_is_known() {
        let seconds = |time: SystemTime| time.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let before = seconds(SystemTime::now()).as_secs() / 86_400;
        let day = u64::from(today().unwrap());
        let after = seconds(SystemTime::now()).as_secs() / 86_400;
        assert!((before..=after).contains(&day));
    }
}
