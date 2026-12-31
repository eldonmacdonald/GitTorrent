//! Cleans the user's commits and tags that aren't published yet, so that a push accepts
//! them.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::path::Path;

use gittorrent_core::identity::Profile;
use gittorrent_core::store::Store;
use gittorrent_core::url::{RepoUrl, URL_SCHEME};
use gittorrent_gitio::pack::Object;
use gittorrent_gitio::repo::Repo;
use gittorrent_gitio::sanitize::{Cleaned, clean_all, find_details};

use crate::commits::{author, list_published, short, title};
use crate::fetch;
use crate::links::printable;

/// Cleans everything in the history of the local branches and tags that isn't published,
/// and returns what to tell the user. An error means that nothing was changed.
pub fn scrub(data_dir: &Path, repo: &Repo, identity: &Profile) -> Result<String, Box<dyn Error>> {
    if repo.is_rebasing()? {
        return Err("git rebase or git am has stopped halfway here, and needs the old commits. Finish or abort that first".into());
    }
    let store = Store::new(data_dir);
    let mut remotes = repo.remotes()?;
    remotes.retain(|(_, url)| url.starts_with(URL_SCHEME));
    if remotes.is_empty() {
        return Err("this repo has no GitTorrent remote, so there is nothing to prepare for a push. To share it, run: gittorrent init".into());
    }
    // The last state that this repo got can be newer than the node's, or older.
    let mut states = Vec::new();
    for (name, url) in &remotes {
        let id = RepoUrl::parse(url)?.repo;
        let known = [
            store.state(id)?,
            store.newest_seen(id)?,
            fetch::load(repo, id)?,
        ];
        let count = states.len();
        states.extend(known.into_iter().flatten().map(|state| (name, state)));
        if states.len() == count {
            return Err(format!(
                "this computer doesn't know what is published at the remote '{name}', and that must not change. To find out, run: git fetch {name}"
            )
            .into());
        }
    }

    let refs = repo.local_refs()?;
    let tips: Vec<_> = refs.values().map(String::as_str).collect();
    let published: Vec<_> = states
        .iter()
        .flat_map(|(_, state)| fetch::hashes(state))
        .collect();
    let mut objects = repo.new_commits_and_tags(&tips, &published)?;
    let author = author(Some(identity));
    let is_revealing = |object: &Object| !find_details(&object.content, &author).is_empty();
    if objects.iter().any(is_revealing) {
        // Reading all of this takes longer.
        let is_sha256 = objects.iter().any(|object| object.hash.len() == 64);
        let mut incomplete = None;
        for (name, state) in &states {
            let (published, has_all) = list_published(&store, state, is_sha256)?;
            objects.retain(|object| !published.contains(&object.hash));
            if !has_all {
                incomplete = Some(name);
            }
        }
        let cleaned = clean_all(objects, &author)?;
        if let Some(name) = incomplete.filter(|_| !cleaned.is_empty()) {
            return Err(format!(
                "this computer doesn't have everything that is published at the remote '{name}', and that must not change. To get it, run: git fetch {name}"
            )
            .into());
        }
        if !cleaned.is_empty() {
            return replace(repo, &refs, &cleaned);
        }
    }
    Ok("There is nothing to scrub: no unpublished commit or tag here shows more about you than your GitTorrent name.".to_owned())
}

/// Moves the branches and tags to the cleaned commits and tags.
fn replace(
    repo: &Repo,
    refs: &BTreeMap<String, String>,
    cleaned: &[Cleaned],
) -> Result<String, Box<dyn Error>> {
    let renamed: HashMap<_, _> = cleaned
        .iter()
        .map(|Cleaned { old, new }| (old.hash.as_str(), new.hash.as_str()))
        .collect();
    let moves: Vec<_> = refs
        .iter()
        .filter_map(|(name, old)| Some((name.as_str(), *renamed.get(old.as_str())?, old.as_str())))
        .collect();
    let new: Vec<_> = cleaned.iter().map(|cleaned| &cleaned.new).collect();
    repo.save(&new)?;
    repo.move_refs(&moves, "gittorrent: scrub")?;
    Ok(describe(cleaned, &moves))
}

fn describe(cleaned: &[Cleaned], moves: &[(&str, &str, &str)]) -> String {
    let mut text = "Cleaned these commits and tags, which have new hashes now:\n".to_owned();
    for Cleaned { old, new } in cleaned {
        let hashes = format!("{} -> {}", short(&old.hash), short(&new.hash));
        text += &if old.is_tag {
            format!("  tag {} ({hashes})\n", title(old))
        } else {
            format!("  commit {hashes} ({})\n", title(old))
        };
    }
    // A tag without a message has no object of its own.
    for (name, new, old) in moves {
        let is_listed = |cleaned: &Cleaned| cleaned.old.is_tag && cleaned.old.hash == *old;
        if let Some(tag) = name.strip_prefix("refs/tags/")
            && !cleaned.iter().any(is_listed)
        {
            let hashes = format!("{} -> {}", short(old), short(new));
            text += &format!("  tag {} ({hashes})\n", printable(tag));
        }
    }
    text + "Their files and messages are the same. To publish them, push again."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(hash: &str, is_tag: bool, content: &str) -> Object {
        Object {
            hash: hash.repeat(40),
            is_tag,
            content: content.as_bytes().to_owned(),
        }
    }

    fn cleaned(old: &str, new: &str, is_tag: bool, content: &str) -> Cleaned {
        Cleaned {
            old: object(old, is_tag, content),
            new: object(new, is_tag, content),
        }
    }

    #[test]
    fn lists_the_old_and_new_hash_of_each_commit_and_tag() {
        let all = [
            cleaned("a", "b", false, "tree 1\n\nThe title\n\nMore\n"),
            cleaned("c", "d", true, "object 1\ntag v1\n\nmessage\n"),
        ];
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|digit| digit.repeat(40));
        let moves = [
            ("HEAD", b.as_str(), a.as_str()),
            ("refs/heads/main", &b, &a),
            // It has no message, so it is only a name for the commit.
            ("refs/tags/plain", &b, &a),
            ("refs/tags/v1", &d, &c),
        ];
        let expected = "Cleaned these commits and tags, which have new hashes now:
  commit aaaaaaaaaaaa -> bbbbbbbbbbbb (The title)
  tag v1 (cccccccccccc -> dddddddddddd)
  tag plain (aaaaaaaaaaaa -> bbbbbbbbbbbb)
Their files and messages are the same. To publish them, push again.";
        assert_eq!(describe(&all, &moves), expected);
    }

    #[test]
    fn titles_cant_change_the_terminal() {
        let all = [
            cleaned("a", "b", false, "tree 1\n\n\u{1b}[2J\n"),
            cleaned("c", "d", true, "object 1\ntag \u{202e}\n\n"),
        ];
        let [a, b] = ["a", "b"].map(|digit| digit.repeat(40));
        let text = describe(&all, &[("refs/tags/\u{202e}x", &b, &a)]);
        assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text}");
    }
}
