//! Publishes changes to a repo's official branches and tags, as a new state that
//! the user signs.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs::File;
use std::io::{self, IsTerminal, Seek, Write};
use std::path::Path;

use gittorrent_core::chunks::Manifest;
use gittorrent_core::files::describe;
use gittorrent_core::identity::LockedIdentity;
use gittorrent_core::records::{Records, State};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::repo::Repo;
use gittorrent_net::protocol::{MAX_MANIFEST, MAX_RECORDS};
use gittorrent_net::swarm::Piece;

use crate::{fetch, local, passphrase};

/// A change to one branch or tag that the user asked git for.
#[derive(Debug, PartialEq, Eq)]
pub struct Update {
    /// What it should point to, by any name that git knows, or `None` to delete it.
    source: Option<String>,
    /// Whether this may drop official commits.
    force: bool,
    /// Its full name.
    pub name: String,
}

impl Update {
    /// Reads a line from git, such as `push refs/heads/main:refs/heads/main`. With
    /// `--force`, there is a plus sign before the first name.
    pub fn parse(line: &str) -> Option<Self> {
        let (source, name) = line.strip_prefix("push ")?.rsplit_once(':')?;
        let forced = source.strip_prefix('+');
        let source = forced.unwrap_or(source);
        Some(Self {
            force: forced.is_some(),
            source: (!source.is_empty()).then(|| source.to_owned()),
            name: name.to_owned(),
        })
    }
}

/// How the user wants to push.
#[derive(Debug, Default)]
pub struct Options {
    /// Only find out what would happen.
    pub dry_run: bool,
    /// Make all of the updates or none.
    pub atomic: bool,
    /// With `--force-with-lease`, the hash that each of these branches and tags
    /// must have now. If it does, the update may drop commits.
    pub leases: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct Pushed {
    /// The number of the new state, or `None` if nothing was published.
    pub number: Option<u64>,
    /// Where others can get the repo from this node, if it didn't have it before.
    pub new_url: Option<RepoUrl>,
    /// Why each update was refused, if it was.
    pub refused: Vec<Option<String>>,
}

/// Makes these updates to the repo at `url`, whose official records are `official`.
/// An error means that nothing was published.
pub fn push(
    data_dir: &Path,
    repo: &Repo,
    url: &RepoUrl,
    official: &Records,
    updates: &[Update],
    options: &Options,
) -> Result<Pushed, Box<dyn Error>> {
    let id = url.repo;
    let proven = official.prove(id)?;
    LockedIdentity::load(data_dir)?
        .filter(|identity| proven.maintainers.contains(&identity.profile().key))
        .ok_or("you aren't a maintainer of this repo, so you can't change its branches and tags. To share your own version as a new repo, remove this remote, then run: gittorrent init")?;
    let store = Store::new(data_dir);
    // Otherwise this is another computer than the one that shared the repo.
    let has_repo = store.state(id)?.is_some();

    let find = |name: &str| repo.find(name).map_err(|error| error.to_string());
    let check_move = |old: &str, new: &str| {
        // Git shows its own explanation for each of these words.
        if repo.find(old).is_err() {
            return Err("fetch first".to_owned());
        }
        match repo.is_ancestor(old, new) {
            Ok(true) => Ok(()),
            Ok(false) => Err("non-fast forward".to_owned()),
            Err(error) => Err(error.to_string()),
        }
    };
    let (refs, mut refused) = change(&proven.state, updates, &options.leases, find, check_move);
    if options.atomic && refused.iter().any(Option::is_some) {
        for reason in &mut refused {
            reason.get_or_insert("another one was refused, and --atomic was used".to_owned());
        }
        return Ok(Pushed {
            number: None,
            new_url: None,
            refused,
        });
    }
    if options.dry_run || refs == proven.state.refs {
        return Ok(Pushed {
            number: None,
            new_url: None,
            refused,
        });
    }

    // Preparing a large push takes a while, so this comes first.
    passphrase::ensure_unlocked(data_dir)?;
    // It has no name, so nothing is left behind if this is stopped.
    let mut pack =
        tempfile::tempfile_in(data_dir).map_err(|e| describe(e, "can't write to", data_dir))?;
    let published: Vec<_> = proven.state.refs.values().map(String::as_str).collect();
    // The user's repo may not have what others already published.
    let mut wanted: Vec<_> = refs.values().map(String::as_str).collect();
    wanted.retain(|hash| !published.contains(hash));
    let has_new = !wanted.is_empty() && repo.write_new_pack(&wanted, &published, &pack)?;
    let mut state = State {
        number: proven.state.number + 1,
        refs,
        ..proven.state.clone()
    };
    let mut new_pack = None;
    if has_new {
        pack.rewind()?;
        let manifest = Manifest::of(&pack)?;
        if manifest.encode().len() > MAX_MANIFEST {
            return Err("these changes are too large to publish".into());
        }
        // This can be the same pack as before, such as when something was deleted
        // and now comes back. Those who have the last state get only what is listed
        // after it, so it has to be listed again.
        state.packs.push(manifest.id());
        new_pack = Some((manifest, pack));
    }
    let signed = passphrase::sign(data_dir, &state)?;
    if official.size() - official.state.len() + signed.len() > MAX_RECORDS {
        return Err("this repo would have too many branches and tags".into());
    }
    let mut new_url = None;
    let is_published = if has_repo {
        let new_pack = new_pack.as_mut().map(|(manifest, pack)| (&*manifest, pack));
        store.update(id, official, signed, new_pack)?
    } else {
        let mut packs = download(data_dir, url, &proven.state)?;
        packs.extend(new_pack);
        let records = Records {
            state: signed,
            ..official.clone()
        };
        new_url = share(data_dir, &store, url, &records, &mut packs)?;
        new_url.is_some()
    };
    if !is_published {
        return Err("another push changed this repo in the meantime, so nothing was published. Run git fetch, then push again".into());
    }
    Ok(Pushed {
        number: Some(state.number),
        new_url,
        refused,
    })
}

/// Gets every pack of a repo that this node doesn't have. The user's git repo has
/// the same commits, but not in the same packs, which others have to get unchanged.
fn download(
    data_dir: &Path,
    url: &RepoUrl,
    state: &State,
) -> Result<Vec<(Manifest, File)>, Box<dyn Error>> {
    if io::stderr().is_terminal() {
        eprintln!(
            "Getting the whole repo, so that others can get it from this computer. This takes a while if it is large..."
        );
    }
    let new_file =
        || tempfile::tempfile_in(data_dir).map_err(|e| describe(e, "can't write to", data_dir));
    let mut packs = Vec::new();
    let mut pack = new_file()?;
    // The daemon has checked every piece.
    local::download(
        data_dir,
        url.clone(),
        fetch::new_packs(state, None),
        |piece| {
            match piece {
                Piece::Chunk(chunk) => pack
                    .write_all(&chunk)
                    .map_err(|e| describe(e, "can't write to", data_dir))?,
                Piece::EndOfPack => {
                    let mut complete = std::mem::replace(&mut pack, new_file()?);
                    complete.rewind()?;
                    packs.push((Manifest::of(&complete)?, complete));
                }
            }
            Ok(())
        },
    )?;
    Ok(packs)
}

/// Makes this node share a repo that it didn't have. Returns the URL with this
/// node's address, or `None` if another push did the same in the meantime.
fn share(
    data_dir: &Path,
    store: &Store,
    url: &RepoUrl,
    records: &Records,
    packs: &mut [(Manifest, File)],
) -> Result<Option<RepoUrl>, Box<dyn Error>> {
    if let Err(error) = store.add(url.repo, records, packs) {
        return match store.state(url.repo)? {
            Some(_) => Ok(None),
            None => Err(error.into()),
        };
    }
    match local::host(data_dir, url.repo) {
        Ok(address) => Ok(Some(RepoUrl {
            repo: url.repo,
            peers: vec![address],
        })),
        Err(error) => {
            store.remove(url.repo)?;
            Err(error)
        }
    }
}

/// Returns the branches and tags after these updates, and why each update was
/// refused, if it was. `find` returns the hash and kind of a git object, and
/// `check_move` fails if moving a branch from one commit to another drops some.
///
/// Git itself refuses some updates that need `--force`, but leaves this to us if it
/// doesn't know the official commit.
fn change(
    state: &State,
    updates: &[Update],
    leases: &BTreeMap<String, String>,
    find: impl Fn(&str) -> Result<(String, String), String>,
    check_move: impl Fn(&str, &str) -> Result<(), String>,
) -> (BTreeMap<String, String>, Vec<Option<String>>) {
    let mut refs = state.refs.clone();
    // What is deleted can make room for something new, whatever comes first.
    for update in updates {
        if update.source.is_none() && update.name != state.default_branch {
            refs.remove(&update.name);
        }
    }
    let mut set = |Update {
                       source,
                       force,
                       name,
                   }: &Update| {
        let Some(source) = source else {
            return if *name == state.default_branch {
                Err("a clone checks this branch out, so it can't be deleted".to_owned())
            } else {
                Ok(())
            };
        };
        if !State::can_contain(name) {
            return Err("only branches and tags can be published".to_owned());
        }
        let (hash, kind) = find(source)?;
        if name.starts_with("refs/heads/") && kind != "commit" {
            return Err(format!(
                "a branch must be at a commit, and this is a {kind}"
            ));
        }
        if let Some(old) = state.refs.get(name)
            && *old != hash
            && !force
            && leases.get(name) != Some(old)
        {
            if name.starts_with("refs/tags/") {
                return Err("already exists".to_owned());
            }
            check_move(old, &hash)?;
        }
        // Git stores a branch `a/b` in a folder `a`, so `a` can't be one too.
        // Nobody could clone a repo that has both.
        let is_in = |inner: &str, outer: &str| {
            inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        if let Some(other) = refs
            .keys()
            .find(|other| is_in(other, name) || is_in(name, other))
        {
            return Err(format!("git can't have it together with {other}"));
        }
        refs.insert(name.clone(), hash);
        Ok(())
    };
    let refused = updates.iter().map(|update| set(update).err()).collect();
    (refs, refused)
}

#[cfg(test)]
mod tests {
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;

    use super::*;

    fn update(line: &str) -> Update {
        Update::parse(line).expect(line)
    }

    #[test]
    fn reads_what_git_asks_for() {
        for (line, source, force, name) in [
            (
                "push refs/heads/a:refs/heads/b",
                Some("refs/heads/a"),
                false,
                "refs/heads/b",
            ),
            (
                "push +HEAD~1:refs/heads/b",
                Some("HEAD~1"),
                true,
                "refs/heads/b",
            ),
            (
                "push main:file:refs/tags/b",
                Some("main:file"),
                false,
                "refs/tags/b",
            ),
            ("push :refs/heads/b", None, false, "refs/heads/b"),
        ] {
            let expected = Update {
                source: source.map(str::to_owned),
                force,
                name: name.to_owned(),
            };
            assert_eq!(Update::parse(line), Some(expected), "{line}");
        }
        for bad in ["push", "push main", "fetch a:b"] {
            assert_eq!(Update::parse(bad), None, "{bad}");
        }
    }

    /// Has the branches `main` and `side` and the tag `v1`.
    fn state() -> State {
        let alice = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        let refs = [("heads/main", "a"), ("heads/side", "b"), ("tags/v1", "a")];
        let refs = refs.map(|(name, hash)| (format!("refs/{name}"), hash.repeat(40)));
        State {
            repo: Genesis::generate(alice.public_key()).unwrap().id(),
            number: 1,
            default_branch: "refs/heads/main".to_owned(),
            refs: refs.into(),
            packs: Vec::new(),
        }
    }

    /// Makes updates in a repo where `new` is a commit that comes after the one on
    /// `main` but not the one on `side`, and `tag` is a tag. Returns what changed,
    /// and why updates were refused.
    fn try_change(lines: &[&str]) -> (Vec<String>, Vec<Option<String>>) {
        try_change_with(lines, &BTreeMap::new())
    }

    fn try_change_with(
        lines: &[&str],
        leases: &BTreeMap<String, String>,
    ) -> (Vec<String>, Vec<Option<String>>) {
        let find = |name: &str| match name {
            "new" => Ok(("c".repeat(40), "commit".to_owned())),
            "tag" => Ok(("d".repeat(40), "tag".to_owned())),
            _ => Err("missing".to_owned()),
        };
        let check_move = |old: &str, _: &str| match &old[..1] {
            "a" => Ok(()),
            _ => Err("drops commits".to_owned()),
        };
        let state = state();
        let updates: Vec<_> = lines.iter().map(|line| update(line)).collect();
        let (refs, refused) = change(&state, &updates, leases, find, check_move);
        let short = |refs: &BTreeMap<String, String>, name: &str| {
            refs.get(name)
                .map_or("-".to_owned(), |hash| hash[..1].to_owned())
        };
        let mut names: Vec<_> = refs.keys().chain(state.refs.keys()).collect();
        names.sort();
        names.dedup();
        let changed = names
            .into_iter()
            .filter(|name| refs.get(*name) != state.refs.get(*name));
        let changed = changed.map(|name| format!("{name} {}", short(&refs, name)));
        (changed.collect(), refused)
    }

    #[test]
    fn branches_and_tags_can_be_added_moved_and_deleted() {
        let (changed, refused) = try_change(&[
            "push new:refs/heads/main",
            "push new:refs/heads/other",
            "push tag:refs/tags/v2",
            "push :refs/heads/side",
            "push :refs/tags/v1",
            "push :refs/heads/unknown",
        ]);
        let expected = [
            "refs/heads/main c",
            "refs/heads/other c",
            "refs/heads/side -",
            "refs/tags/v1 -",
            "refs/tags/v2 d",
        ];
        assert_eq!(changed, expected);
        assert_eq!(refused, [const { None }; 6]);
    }

    #[test]
    fn what_a_clone_couldnt_use_is_refused_and_the_rest_isnt() {
        for (line, reason) in [
            ("push :refs/heads/main", "a clone checks this branch out"),
            ("push new:refs/notes/commits", "only branches and tags"),
            ("push new:refs/stash", "only branches and tags"),
            ("push new:HEAD", "only branches and tags"),
            ("push tag:refs/heads/side", "this is a tag"),
            ("push missing:refs/heads/side", "missing"),
            (
                "push new:refs/heads/side/x",
                "together with refs/heads/side",
            ),
            ("push new:refs/tags", "only branches and tags"),
        ] {
            let (changed, refused) = try_change(&[line, "push new:refs/tags/ok"]);
            assert_eq!(changed, ["refs/tags/ok c"], "{line}");
            assert_eq!(refused[1], None, "{line}");
            let refused = refused[0].as_deref().expect(line);
            assert!(refused.contains(reason), "{line}: {refused}");
        }
    }

    #[test]
    fn dropping_commits_needs_force_or_a_lease_that_still_fits() {
        for (name, reason) in [
            ("refs/heads/side", "drops commits"),
            ("refs/tags/v1", "already exists"),
        ] {
            let (plain, forced) = (format!("push new:{name}"), format!("push +new:{name}"));
            let changed = vec![format!("{name} c")];
            let refused = (vec![], vec![Some(reason.to_owned())]);
            assert_eq!(try_change(&[&plain]), refused);
            assert_eq!(try_change(&[&forced]), (changed.clone(), vec![None]));

            let lease = |hash: String| BTreeMap::from([(name.to_owned(), hash)]);
            let now = state().refs[name].clone();
            let fits = try_change_with(&[&plain], &lease(now));
            assert_eq!(fits, (changed, vec![None]));
            let stale = try_change_with(&[&plain], &lease("e".repeat(40)));
            assert_eq!(stale, refused);
        }
    }

    #[test]
    fn a_folder_can_replace_a_branch_that_is_deleted_at_the_same_time() {
        let replace = ["push new:refs/heads/side/x", "push :refs/heads/side"];
        let (changed, refused) = try_change(&replace);
        assert_eq!(changed, ["refs/heads/side -", "refs/heads/side/x c"]);
        assert_eq!(refused, [None, None]);

        let both = ["push new:refs/heads/x/y", "push new:refs/heads/x"];
        let (changed, refused) = try_change(&both);
        assert_eq!(changed, ["refs/heads/x/y c"]);
        assert!(refused[0].is_none() && refused[1].is_some());
        // Only whole parts of a name count.
        let (changed, _) = try_change(&["push new:refs/heads/side-x"]);
        assert_eq!(changed, ["refs/heads/side-x c"]);
    }
}
